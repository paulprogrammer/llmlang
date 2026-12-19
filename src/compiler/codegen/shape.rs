use crate::compiler::ast::FieldType;
use crate::compiler::codegen::CodeGen;

impl<'ctx> CodeGen<'ctx> {
    pub fn gen_shape(&self, name: &str, fields: &[String], types: &[FieldType], exported: bool) {
        if exported {
            self.has_exports.set(true);
            self.exports.borrow_mut().push(name.to_string());
        }
        self.shapes.borrow_mut().insert(name.to_string(), fields.to_vec());
        self.shape_types.borrow_mut().insert(name.to_string(), types.to_vec());
    }
}
