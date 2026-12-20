use crate::compiler::ast::{Expr, Param};
use crate::compiler::lexer::Token;

/// Translates a pure numeric map body into an OpenCL kernel when supported.
pub fn translate_to_opencl(params: &[Param], body: &Expr) -> Option<String> {
    let mut stack_names = Vec::new();
    for i in 0..params.len() {
        stack_names.push(format!("param_{}", i));
    }

    fn translate_expr(expr: &Expr, stack_names: &mut Vec<String>) -> Result<String, String> {
        match expr {
            Expr::Integer(i) => Ok(i.to_string()),
            Expr::Float(f) => Ok(f.to_string()),
            Expr::DeBruijn(idx) => {
                if *idx >= stack_names.len() {
                    return Err("Invalid DeBruijn index".to_string());
                }
                let actual_idx = stack_names.len() - 1 - idx;
                Ok(stack_names[actual_idx].clone())
            }
            Expr::BinaryOp(op, left, right) => {
                let l = translate_expr(left, stack_names)?;
                let r = translate_expr(right, stack_names)?;
                let op_str = match op {
                    Token::Add => "+",
                    Token::Sub => "-",
                    Token::Mul => "*",
                    Token::Div => "/",
                    Token::Eq => "==",
                    Token::Lt => "<",
                    Token::Gt => ">",
                    _ => return Err(format!("Unsupported operator {:?}", op)),
                };
                Ok(format!("({} {} {})", l, op_str, r))
            }
            Expr::Let(name, val_expr, body_expr) => {
                let val = translate_expr(val_expr, stack_names)?;
                let local_name = format!("local_{}", name);
                stack_names.push(local_name.clone());
                let body_str = translate_expr(body_expr, stack_names)?;
                stack_names.pop();
                Ok(format!("({{ long {} = {}; {}; }})", local_name, val, body_str))
            }
            Expr::If(cond, true_branch, false_branch) => {
                let c = translate_expr(cond, stack_names)?;
                let t = translate_expr(true_branch, stack_names)?;
                let f = translate_expr(false_branch, stack_names)?;
                Ok(format!("(({}) ? ({}) : ({}))", c, t, f))
            }
            _ => Err(format!(
                "Unsupported expression in OpenCL translator: {:?}",
                expr
            )),
        }
    }

    let expr_str = translate_expr(body, &mut stack_names).ok()?;
    let mut kernel = String::new();
    kernel.push_str("__kernel void map_kernel(__global const long* input, __global long* output, const long count) {\n");
    kernel.push_str("    int id = get_global_id(0);\n");
    kernel.push_str("    if (id < count) {\n");
    kernel.push_str("        long param_0 = input[id];\n");
    kernel.push_str(&format!("        output[id] = {};\n", expr_str));
    kernel.push_str("    }\n");
    kernel.push_str("}\n");
    Some(kernel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::ast::{FieldType, ParamType};

    #[test]
    fn opencl_translates_arithmetic_let_and_if() {
        let params = vec![Param {
            name: "x".to_string(),
            expand: false,
            ty: ParamType::Kind(FieldType::Int),
        }];
        let body = Expr::Let(
            "t".to_string(),
            Box::new(Expr::BinaryOp(
                Token::Mul,
                Box::new(Expr::DeBruijn(0)),
                Box::new(Expr::Integer(2)),
            )),
            Box::new(Expr::If(
                Box::new(Expr::BinaryOp(
                    Token::Gt,
                    Box::new(Expr::DeBruijn(0)),
                    Box::new(Expr::Integer(10)),
                )),
                Box::new(Expr::DeBruijn(0)),
                Box::new(Expr::Integer(0)),
            )),
        );
        let kernel = translate_to_opencl(&params, &body).expect("expected OpenCL kernel");
        assert!(kernel.contains("__kernel void map_kernel"));
        assert!(kernel.contains("(param_0 * 2)"));
    }

    #[test]
    fn opencl_rejects_strings_bitwise_and_bad_debruijn() {
        let params = vec![Param {
            name: "x".to_string(),
            expand: false,
            ty: ParamType::Kind(FieldType::Int),
        }];
        assert!(translate_to_opencl(&params, &Expr::String("hi".to_string())).is_none());
        assert!(translate_to_opencl(
            &params,
            &Expr::BinaryOp(
                Token::BitAnd,
                Box::new(Expr::DeBruijn(0)),
                Box::new(Expr::Integer(1)),
            )
        )
        .is_none());
        assert!(translate_to_opencl(&params, &Expr::DeBruijn(3)).is_none());
    }
}
