use crate::compiler::ast::{FieldType, ParamType};
use std::collections::HashMap;
use std::path::Path;

pub trait SignatureResolver {
    fn resolve(&self, module: &str, import_paths: &[String], filename: &str) -> Result<String, String>;
}

pub struct FsSignatureResolver;

impl SignatureResolver for FsSignatureResolver {
    fn resolve(&self, module: &str, import_paths: &[String], filename: &str) -> Result<String, String> {
        if module == "io" {
            return Ok("@ffi\n\
: stdin 0 -> handle\n\
: stdout 0 -> handle\n\
: stderr 0 -> handle\n\
: dir_open 1 -> handle path:str\n\
: dir_next 1 -> bool dir:handle\n\
: dir_close 1 -> int dir:handle\n\
: entry_name 1 -> str dir:handle\n\
: entry_path 1 -> str dir:handle\n\
: entry_type 1 -> str dir:handle\n\
: entry_is_dir 1 -> bool dir:handle\n\
: entry_is_file 1 -> bool dir:handle\n\
: entry_is_symlink 1 -> bool dir:handle\n\
: entry_size 1 -> int dir:handle\n\
: entry_mtime 1 -> int dir:handle\n\
: mkdir 1 -> bool path:str\n\
: mkdir_all 1 -> bool path:str\n\
: rmdir 1 -> bool path:str\n\
: remove 1 -> bool path:str\n\
: rename 2 -> bool old_path:str new_path:str\n\
: exists 1 -> bool path:str\n\
: is_dir 1 -> bool path:str\n\
: is_file 1 -> bool path:str\n\
: is_symlink 1 -> bool path:str\n\
: file_size 1 -> int path:str\n\
: file_mtime 1 -> int path:str\n\
: cwd 0 -> str\n\
: chdir 1 -> bool path:str\n".to_string());
        }
        if module == "args" {
            return Ok("@ffi\n\
: count 0 -> int\n\
: get 1 -> str idx:int\n\
: program 0 -> str\n\
: parser 1 -> handle spec:str\n\
: parser_from 2 -> handle spec:str args_nl:str\n\
: add_arg 2 -> int p:handle arg:str\n\
: add_opt 4 -> int p:handle short_opt:str long_opt:str has_arg:int\n\
: next 1 -> str p:handle\n\
: value 1 -> str p:handle\n\
: opt 1 -> str p:handle\n\
: parse 1 -> bool p:handle\n\
: has 2 -> bool p:handle name:str\n\
: opt_count 2 -> int p:handle name:str\n\
: get_opt 2 -> str p:handle name:str\n\
: get_opt_or 3 -> str p:handle name:str fallback:str\n\
: pos_count 1 -> int p:handle\n\
: pos 2 -> str p:handle idx:int\n".to_string());
        }
        if module == "http" {
            return Ok("@ffi\n\
: get 1 -> str url:str\n\
: post 2 -> str url:str body:str\n\
: serve 1 -> handle port:str\n\
: https_serve 4 -> handle port:str cert:str key:str legacy:int\n\
: accept 1 -> handle srv:handle\n\
: respond 2 -> int req:handle data:str\n\
: decode 1 -> str s:str\n\
: encode 1 -> str s:str\n\
: get_header 2 -> str req:handle name:str\n\
: cookie 2 -> str req:handle name:str\n\
: query_param 2 -> str req:handle key:str\n\
: form_param 2 -> str body:str key:str\n\
: bearer_token 1 -> str req:handle\n\
: serve_rt 2 -> int srv:handle dispatch:fn\n\
: set_limit 3 -> int srv:handle name:str value:int\n\
: reply 4 -> int req:handle status:int headers:str body:str\n\
: reply_bytes 4 -> int req:handle status:int headers:str body:bytes\n\
: problem 4 -> int req:handle status:int detail:str extra_hdrs:str\n\
: body 1 -> bytes req:handle\n\
: read_body 2 -> bytes req:handle max:int\n\
: body_error 1 -> int req:handle\n\
: fetch 4 -> str method:str url:str headers:str body:str\n\
: ctx_int 2 -> int req:handle key:str\n\
: ctx_str 2 -> str req:handle key:str\n\
: ctx_bytes 2 -> bytes req:handle key:str\n\
: ctx_handle 2 -> handle req:handle key:str\n\
: set_ctx_int 3 -> int req:handle key:str value:int\n\
: set_ctx_str 3 -> int req:handle key:str value:str\n\
: set_ctx_bytes 3 -> int req:handle key:str value:bytes\n\
: set_ctx_handle 3 -> int req:handle key:str value:handle\n\
: guard_reset 0 -> int\n\
: guard_deny 1 -> int req:handle\n\
: set_guard_deny 1 -> int fn_ptr:fn\n".to_string());
        }
        if module == "db" {
            return Ok("@ffi\n\
: connect 2 -> handle driver:str conn:str\n\
: connect_binding 2 -> handle driver:str binding:str\n\
: query 4 -> any_shape db:handle sql:str shape:str params:any_shape\n\
: exec 3 -> int db:handle sql:str params:any_shape\n\
: insert 3 -> int db:handle table:str rows:any_shape\n\
: get 4 -> any_shape db:handle table:str shape:str key:any_shape\n\
: error 1 -> str db:handle\n\
: load_driver 1 -> int path:str\n\
: null 0 -> str\n\
: is_null 1 -> bool v:str\n".to_string());
        }
        if module == "json" {
            return Ok("@ffi\n\
: parse 1 -> handle s:str\n\
: stringify 1 -> str h:handle\n\
: get 2 -> handle h:handle key:str\n\
: get_int 2 -> int h:handle key:str\n\
: get_float 2 -> f64 h:handle key:str\n\
: get_bool 2 -> bool h:handle key:str\n\
: get_money 2 -> money h:handle key:str\n\
: get_str 2 -> str h:handle key:str\n\
: get_obj 2 -> handle h:handle key:str\n\
: get_arr 2 -> handle h:handle key:str\n\
: has 2 -> bool h:handle key:str\n\
: is_null 1 -> bool h:handle\n\
: type_of 1 -> str h:handle\n\
: as_int 1 -> int h:handle\n\
: as_float 1 -> f64 h:handle\n\
: as_bool 1 -> bool h:handle\n\
: as_money 1 -> money h:handle\n\
: as_str 1 -> str h:handle\n\
: obj_len 1 -> int h:handle\n\
: obj_key 2 -> str h:handle idx:int\n\
: keys 1 -> handle h:handle\n\
: arr_len 1 -> int h:handle\n\
: arr_get 2 -> handle h:handle idx:int\n\
: arr_contains_str 2 -> bool arr:handle target:str\n".to_string());
        }
        if module == "file" {
            return Ok("@ffi\n: open 2 -> handle path:str mode:str\n: close 1 -> int h:handle\n".to_string());
        }
        if module == "crypto" {
            return Ok("@ffi\n\
: sign 2 -> str key:str data:str\n\
: verify 3 -> int key:str sig:str data:str\n\
: encrypt 2 -> str key:str data:str\n\
: decrypt 2 -> str key:str data:str\n\
: random_bytes 1 -> bytes n:int\n\
: sha256 1 -> bytes data:bytes\n\
: hmac_sha256 2 -> bytes key:bytes data:bytes\n\
: ct_eq 2 -> bool a:str b:str\n\
: ct_eq_bytes 2 -> bool a:bytes b:bytes\n".to_string());
        }
        if module == "cms" {
            return Ok("@ffi\n: unwrap 2 -> str data:str key:str\n".to_string());
        }
        if module == "num" {
            return Ok("@ffi\n: int 1 -> int s:str\n: float 1 -> f64 s:str\n: money 1 -> money s:str\n: to_money 1 -> money x:f64\n: to_float 1 -> f64 m:money\n".to_string());
        }
        if module == "err" {
            // Per-task last error set by components (see errors.c).
            return Ok("@ffi\n: code 0 -> int\n: msg 0 -> str\n: clear 0 -> int\n: fail 2 -> int code:int msg:str\n".to_string());
        }
        if module == "str" {
            return Ok("@ffi\n\
: eq 2 -> bool a:str b:str\n\
: eq_ci 2 -> bool a:str b:str\n\
: eq_flat 2 -> bool a:str b:str\n\
: eq_opts 3 -> bool a:str b:str flags:int\n\
: fold 2 -> str s:str flags:int\n\
: cmp 2 -> int a:str b:str\n\
: trim 1 -> str s:str\n\
: trim_left 1 -> str s:str\n\
: trim_right 1 -> str s:str\n\
: repeat 2 -> str s:str n:int\n\
: pad_left 2 -> str s:str width:int\n\
: pad_right 2 -> str s:str width:int\n\
: rfind 2 -> int hay:str needle:str\n\
: regex_cache_config 2 -> int cap:int policy:str\n\
: regex_cache_clear 0 -> int\n\
: regex_cache_stats 0 -> str\n\
: starts_with 2 -> bool s:str prefix:str\n\
: ends_with 2 -> bool s:str suffix:str\n\
: contains 2 -> bool s:str needle:str\n".to_string());
        }
        if module == "env" {
            return Ok("@ffi\n\
: get 1 -> str key:str\n\
: get_or 2 -> str key:str fallback:str\n\
: get_int_or 3 -> int key:str fallback:int min_val:int\n\
: get_bool_or 2 -> bool key:str fallback:bool\n".to_string());
        }
        if module == "dict" {
            return Ok("@ffi\n\
: new 0 -> handle\n\
: len 1 -> int d:handle\n\
: has 2 -> bool d:handle key:str\n\
: remove 2 -> bool d:handle key:str\n\
: clear 1 -> int d:handle\n\
: key_at 2 -> str d:handle idx:int\n\
: set_int 3 -> int d:handle key:str val:int\n\
: get_int 2 -> int d:handle key:str\n\
: get_int_or 3 -> int d:handle key:str fb:int\n\
: set_money 3 -> int d:handle key:str val:money\n\
: get_money 2 -> money d:handle key:str\n\
: get_money_or 3 -> money d:handle key:str fb:money\n\
: set_float 3 -> int d:handle key:str val:f64\n\
: get_float 2 -> f64 d:handle key:str\n\
: get_float_or 3 -> f64 d:handle key:str fb:f64\n\
: set_str 3 -> int d:handle key:str val:str\n\
: get_str 2 -> str d:handle key:str\n\
: get_str_or 3 -> str d:handle key:str fb:str\n\
: set_bytes 3 -> int d:handle key:str val:bytes\n\
: get_bytes 2 -> bytes d:handle key:str\n".to_string());
        }
        if module == "bytes" {
            // core-bytes. Return types determine ownership deterministically via returns_ptr().
            return Ok("@ffi\n\
: from_str 1 -> bytes s:str\n\
: to_str 1 -> str b:bytes\n\
: len 1 -> int b:bytes\n\
: at 2 -> int b:bytes idx:int\n\
: slice 3 -> bytes b:bytes off:int len:int\n\
: concat 2 -> bytes a:bytes b:bytes\n\
: eq 2 -> bool a:bytes b:bytes\n\
: cmp 2 -> int a:bytes b:bytes\n\
: find 2 -> int hay:bytes needle:bytes\n\
: rfind 2 -> int hay:bytes needle:bytes\n\
: b64url 1 -> str b:bytes\n\
: b64 1 -> str b:bytes\n\
: from_b64url 1 -> bytes s:str\n\
: from_b64 1 -> bytes s:str\n\
: hex 1 -> str b:bytes\n\
: from_hex 1 -> bytes s:str\n\
: read_file 2 -> bytes path:str max_len:int\n\
: write_file 2 -> int path:str b:bytes\n".to_string());
        }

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

/// One parsed `.llmi` signature file.
pub struct Signature {
    pub funcs: Vec<(String, usize)>,
    pub shapes: Vec<(String, Vec<String>, Vec<FieldType>)>,
    pub ffi: bool,
    /// Declared parameter types per function.
    pub params: HashMap<String, Vec<ParamType>>,
    /// Declared return type per function (`-> type`).
    pub returns: HashMap<String, ParamType>,
}

/// Parses `.llmi` text, returning `(code, explanation)` on failure.
pub fn parse_signature_detailed(content: &str) -> Result<Signature, (String, String)> {
    let mut funcs = Vec::new();
    let mut shapes = Vec::new();
    let mut params = HashMap::new();
    let mut returns = HashMap::new();
    let mut ffi = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line == "@ffi" {
            ffi = true;
        } else if let Some(rest) = line.strip_prefix(':') {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 2 {
                return Err((
                    "E022".to_string(),
                    format!("malformed interface entry ':{}'", rest),
                ));
            }
            let Ok(arity) = parts[1].parse::<usize>() else {
                return Err((
                    "E022".to_string(),
                    format!("invalid arity in interface entry ':{}'", rest),
                ));
            };
            let mut ret_ty: Option<ParamType> = None;
            let mut typed: Vec<&str> = Vec::new();
            let mut k = 2;
            while k < parts.len() {
                let tok = parts[k];
                if tok == "->" && k + 1 < parts.len() {
                    let Some(rt) = ParamType::parse_builtin(parts[k + 1]) else {
                        return Err((
                            "E022".to_string(),
                            format!("unknown return type '{}' in interface '{}'", parts[k + 1], parts[0]),
                        ));
                    };
                    ret_ty = Some(rt);
                    k += 1;
                } else if tok.contains(':') {
                    typed.push(tok);
                } else {
                    return Err((
                        "E022".to_string(),
                        format!("unexpected token '{}' in interface '{}'", tok, parts[0]),
                    ));
                }
                k += 1;
            }
            let Some(rt) = ret_ty else {
                return Err((
                    "E022".to_string(),
                    format!("interface function '{}' must declare a return type (-> type)", parts[0]),
                ));
            };
            if typed.len() != arity {
                return Err((
                    "E022".to_string(),
                    format!(
                        "interface function '{}' (arity {}) must declare param:type for every parameter",
                        parts[0], arity
                    ),
                ));
            }
            let mut param_types = Vec::with_capacity(arity);
            for p in &typed {
                let Some((pname, t)) = p.split_once(':') else {
                    return Err(("E022".to_string(), format!("malformed parameter '{}' in '{}'", p, parts[0])));
                };
                let Some(pt) = ParamType::parse_builtin(t) else {
                    return Err((
                        "E022".to_string(),
                        format!("interface parameter '{}:{}' of '{}' has unknown type", pname, t, parts[0]),
                    ));
                };
                param_types.push(pt);
            }
            funcs.push((parts[0].to_string(), arity));
            params.insert(parts[0].to_string(), param_types);
            returns.insert(parts[0].to_string(), rt);
        } else if let Some(rest) = line.strip_prefix('#') {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.is_empty() {
                return Err((
                    "E022".to_string(),
                    format!("malformed shape interface entry '{}'", line),
                ));
            }
            let name = parts[0].to_string();
            let mut fields: Vec<String> = Vec::new();
            let mut types = Vec::new();
            for p in &parts[1..] {
                let Some((f, t)) = p.split_once(':') else {
                    return Err((
                        "E022".to_string(),
                        format!("interface field '{}' on '{}' must declare a type (field:type)", p, name),
                    ));
                };
                let Some(ft) = FieldType::parse(t) else {
                    return Err((
                        "E022".to_string(),
                        format!("interface field '{}:{}' on '{}' has unknown type", f, t, name),
                    ));
                };
                if fields.iter().any(|existing| existing == f) {
                    return Err((
                        "E023".to_string(),
                        format!("interface shape '{}' declares field '{}' twice", name, f),
                    ));
                }
                fields.push(f.to_string());
                types.push(ft);
            }
            shapes.push((name, fields, types));
        } else {
            return Err((
                "E022".to_string(),
                format!("unexpected line in interface file: '{}'", line),
            ));
        }
    }
    Ok(Signature { funcs, shapes, ffi, params, returns })
}

/// Parses `.llmi` text. Function lines are `: name arity -> ret_type [param:type ...]`;
/// shape lines are `# Name field:type ...`; a `@ffi` line marks a C component module.
pub fn parse_signature(content: &str) -> Result<Signature, String> {
    parse_signature_detailed(content).map_err(|(code, _)| code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_llmi_with_ffi_shapes_and_comments() {
        let sig = parse_signature(
            "// comment\n@ffi\n# Item id:int raw:json\n: save 2 -> int h:handle row:Item\n: pipe 1 -> chan:Item q:chan:int\n",
        )
        .unwrap();
        assert!(sig.ffi);
        assert_eq!(sig.shapes.len(), 1);
        assert_eq!(sig.shapes[0].0, "Item");
        assert_eq!(sig.funcs, vec![("save".to_string(), 2), ("pipe".to_string(), 1)]);
        assert_eq!(sig.returns.get("pipe"), Some(&ParamType::Chan(Box::new(ParamType::Shape("Item".to_string())))));
        assert_eq!(sig.returns["save"], ParamType::Kind(FieldType::Int));
    }

    #[test]
    fn rejects_malformed_signatures() {
        assert_eq!(parse_signature(": broken\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature(": add nope -> int\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature(": add 1 x:int\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature(": add 2 -> int x:int\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature("# Row x\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature("# Row x:wat\n").err(), Some("E022".to_string()));
        assert_eq!(parse_signature("stray token\n").err(), Some("E022".to_string()));
    }

    #[test]
    fn resolves_builtin_modules_and_missing_module_e017() {
        let r = FsSignatureResolver;
        for m in ["io", "args", "http", "db", "json", "file", "crypto", "cms", "num", "err", "str", "dict", "bytes", "env"] {
            let src = r.resolve(m, &[], "test.llm").unwrap();
            let sig = parse_signature(&src).unwrap();
            assert!(sig.ffi);
            assert!(!sig.funcs.is_empty());
        }
        assert_eq!(r.resolve("no_such_mod_xyz", &[], "test.llm"), Err("E017".to_string()));
    }

    #[test]
    fn abi_freeze_validates_crypto_signatures_and_codegen_llmi_roundtrip() {
        use crate::compiler::codegen::CodeGen;
        use crate::compiler::hir::lower::lower_module;
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::Config;
        use inkwell::context::Context;

        let r = FsSignatureResolver;
        let crypto_src = r.resolve("crypto", &[], "test.llm").unwrap();
        assert!(crypto_src.contains(": sign 2 -> str key:str data:str"), "{}", crypto_src);
        assert!(crypto_src.contains(": verify 3 -> int key:str sig:str data:str"), "{}", crypto_src);
        assert!(crypto_src.contains(": random_bytes 1 -> bytes n:int"), "{}", crypto_src);
        assert!(crypto_src.contains(": sha256 1 -> bytes data:bytes"), "{}", crypto_src);
        assert!(crypto_src.contains(": hmac_sha256 2 -> bytes key:bytes data:bytes"), "{}", crypto_src);
        assert!(crypto_src.contains(": ct_eq 2 -> bool a:str b:str"), "{}", crypto_src);
        assert!(crypto_src.contains(": ct_eq_bytes 2 -> bool a:bytes b:bytes"), "{}", crypto_src);
        let crypto_sig = parse_signature(&crypto_src).unwrap();
        assert_eq!(
            crypto_sig.params["verify"],
            vec![
                ParamType::Kind(FieldType::Str),
                ParamType::Kind(FieldType::Str),
                ParamType::Kind(FieldType::Str),
            ]
        );
        assert_eq!(
            crypto_sig.params["random_bytes"],
            vec![ParamType::Kind(FieldType::Int)]
        );
        assert_eq!(
            crypto_sig.returns["random_bytes"],
            ParamType::Kind(FieldType::Bytes)
        );
        assert_eq!(
            crypto_sig.params["sha256"],
            vec![ParamType::Kind(FieldType::Bytes)]
        );
        assert_eq!(
            crypto_sig.returns["sha256"],
            ParamType::Kind(FieldType::Bytes)
        );
        assert_eq!(
            crypto_sig.params["hmac_sha256"],
            vec![
                ParamType::Kind(FieldType::Bytes),
                ParamType::Kind(FieldType::Bytes),
            ]
        );
        assert_eq!(
            crypto_sig.returns["hmac_sha256"],
            ParamType::Kind(FieldType::Bytes)
        );
        assert_eq!(
            crypto_sig.params["ct_eq"],
            vec![
                ParamType::Kind(FieldType::Str),
                ParamType::Kind(FieldType::Str),
            ]
        );
        assert_eq!(
            crypto_sig.returns["ct_eq"],
            ParamType::Kind(FieldType::Bool)
        );
        assert_eq!(
            crypto_sig.params["ct_eq_bytes"],
            vec![
                ParamType::Kind(FieldType::Bytes),
                ParamType::Kind(FieldType::Bytes),
            ]
        );
        assert_eq!(
            crypto_sig.returns["ct_eq_bytes"],
            ParamType::Kind(FieldType::Bool)
        );

        let src = "X # Entry id:int amount:money ratio:f64 active:bool payload:bytes raw:json title:str\n\
                   X : inspect:Entry row:Entry scale:f64 h:handle\n    $ row\n";
        let mut parser = Parser::new(Lexer::new(src), "entry_abi.llm".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        let ctx = Context::create();
        let cg = CodeGen::new(&ctx, "entry_abi.llm", Config::default());
        let hir = lower_module(&exprs, &cg.lower_options(false, HashMap::new(), HashMap::new())).unwrap();
        cg.emit_hir_module(&hir).unwrap();
        let llmi = cg.emit_signature_file();
        let reparsed = parse_signature(&llmi).unwrap();
        assert_eq!(reparsed.shapes.len(), 1);
        assert_eq!(reparsed.shapes[0].0, "Entry");
        assert_eq!(reparsed.shapes[0].2.len(), 7);
        assert_eq!(
            reparsed.params["inspect"],
            vec![
                ParamType::Shape("Entry".to_string()),
                ParamType::Kind(FieldType::F64),
                ParamType::Handle,
            ]
        );
        assert_eq!(reparsed.returns["inspect"], ParamType::Shape("Entry".to_string()));
    }
}
