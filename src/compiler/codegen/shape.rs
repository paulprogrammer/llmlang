use crate::compiler::ast::{infer_shape_from_stack_with_expand, Expr, FieldType};
use crate::compiler::codegen::{CodeGen, StackItem};
use std::collections::HashMap;

impl<'ctx> CodeGen<'ctx> {
    pub fn gen_shape(&self, name: &str, fields: &[String], types: &[FieldType], exported: bool) {
        if exported { 
            self.has_exports.set(true); 
            self.exports.borrow_mut().push(name.to_string());
        }
        self.shapes.borrow_mut().insert(name.to_string(), fields.to_vec());
        self.shape_types.borrow_mut().insert(name.to_string(), types.to_vec());
    }

    /// Declared type of the field at column `field_idx` (1-based, as in the
    /// instance layout) of `shape`, when the shape is known.
    pub fn field_type_at(&self, shape: Option<&str>, field_idx: usize) -> Option<FieldType> {
        let shape = shape?;
        self.shape_types.borrow().get(shape)?.get(field_idx.checked_sub(1)?).copied()
    }

    /// Field list for the runtime's JSON and binding helpers: `name:type` per field.
    pub fn typed_fields_csv(&self, shape: &str) -> Option<String> {
        let shapes = self.shapes.borrow();
        let fields = shapes.get(shape)?;
        let types = self.shape_types.borrow();
        let types = types.get(shape)?;
        Some(
            fields
                .iter()
                .enumerate()
                .map(|(i, f)| format!("{}:{}", f, types[i].name()))
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    pub fn infer_shape(&self, expr: &Expr, stack: &[StackItem<'ctx>]) -> Option<String> {
        let empty = HashMap::new();
        self.infer_shape_in(expr, stack, &empty)
    }

    pub fn infer_shape_in(
        &self,
        expr: &Expr,
        stack: &[StackItem<'ctx>],
        expand_map: &HashMap<String, usize>,
    ) -> Option<String> {
        let stack_shapes: Vec<Option<String>> = stack.iter().map(|item| item.shape.clone()).collect();
        infer_shape_from_stack_with_expand(expr, &stack_shapes, &self.fn_result_shapes.borrow(), expand_map)
    }
}
