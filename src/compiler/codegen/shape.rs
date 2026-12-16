use crate::compiler::ast::{Expr, FieldType};
use crate::compiler::codegen::{CodeGen, StackItem};

impl<'ctx> CodeGen<'ctx> {
    pub fn gen_shape(&self, name: &str, fields: &[String], types: &[Option<FieldType>], exported: bool) {
        if exported { 
            self.has_exports.set(true); 
            self.exports.borrow_mut().push(name.to_string());
        }
        self.shapes.borrow_mut().insert(name.to_string(), fields.to_vec());
        self.shape_types.borrow_mut().insert(name.to_string(), types.to_vec());
    }

    /// Declared type of the field at column `field_idx` (1-based, as in the
    /// instance layout) of `shape`, when the shape is known and typed.
    pub fn field_type_at(&self, shape: Option<&str>, field_idx: usize) -> Option<FieldType> {
        let shape = shape?;
        self.shape_types.borrow().get(shape)?.get(field_idx.checked_sub(1)?).copied().flatten()
    }

    /// Field list for the runtime's JSON and binding helpers: `name` for an
    /// untyped field, `name:type` for a typed one.
    pub fn typed_fields_csv(&self, shape: &str) -> Option<String> {
        let shapes = self.shapes.borrow();
        let fields = shapes.get(shape)?;
        let types = self.shape_types.borrow();
        let types = types.get(shape);
        Some(
            fields
                .iter()
                .enumerate()
                .map(|(i, f)| match types.and_then(|t| t.get(i).copied().flatten()) {
                    Some(t) => format!("{}:{}", f, t.name()),
                    None => f.clone(),
                })
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    pub fn infer_shape(&self, expr: &Expr, stack: &[StackItem<'ctx>]) -> Option<String> {
        match expr {
            Expr::New(name, _) => Some(name.clone()),
            Expr::Unpack(_, name) | Expr::Join(_, _, _, name) => Some(name.clone()),
            Expr::Map(e, _, _) => self.infer_shape(e, stack),
            Expr::Filter(e, _) => self.infer_shape(e, stack),
            Expr::DeBruijn(idx) => {
                if *idx < stack.len() {
                    stack[stack.len() - 1 - idx].shape.clone()
                } else {
                    None
                }
            }
            Expr::Move(inner) | Expr::Borrow(inner) | Expr::MutBorrow(inner) => self.infer_shape(inner, stack),
            // `db query conn sql "Shape" params` returns rows of that shape.
            Expr::Apply(f, args) => match (&**f, args.get(2)) {
                (Expr::Identifier(name), Some(Expr::String(shape))) if name == "query" || (name == "get" && args.len() == 4) => Some(shape.clone()),
                (Expr::Identifier(name), _) => self.fn_result_shapes.borrow().get(name).cloned(),
                _ => None,
            },
            _ => None,
        }
    }
}
