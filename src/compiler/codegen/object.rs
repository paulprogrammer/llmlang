use crate::compiler::codegen::CodeGen;
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::FileType;
use inkwell::OptimizationLevel;

impl<'ctx> CodeGen<'ctx> {
    pub fn emit_to_file(&self, path: &str) -> Result<(), String> {
        let sel = crate::compiler::targets::select(
            self.config.target.as_deref(),
            self.config.cpu.as_deref(),
        )?;
        let target_machine = sel
            .target
            .create_target_machine(
                &sel.triple,
                &sel.cpu,
                &sel.features,
                OptimizationLevel::Aggressive,
                // PIC: binaries are linked as PIE so the runtime can tell file
                // descriptors from heap pointers (core-fd-handles).
                inkwell::targets::RelocMode::PIC,
                inkwell::targets::CodeModel::Default,
            )
            .ok_or_else(|| "Could not create target machine".to_string())?;

        // The module carries the chosen target, so data layout and ABI
        // lowering match it (cross builds included).
        self.module.set_triple(&sel.triple);
        self.module
            .set_data_layout(&target_machine.get_target_data().get_data_layout());

        // Unwind tables on every function: a panic unwinds through
        // generated frames to the nearest trap, running their cleanup
        // blocks (SPEC-panic-unwinding.md). 2 = asynchronous tables, as
        // clang emits for C.
        {
            let uwtable = inkwell::attributes::Attribute::get_named_enum_kind_id("uwtable");
            let mut f = self.module.get_first_function();
            while let Some(func) = f {
                if func.count_basic_blocks() > 0 {
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_enum_attribute(uwtable, 2),
                    );
                }
                f = func.get_next_function();
            }
        }

        // AddressSanitizer: functions opt in with sanitize_address, and the
        // asan pass runs after the optimizer, as clang places it. Frame
        // pointers keep the reports' stack traces readable.
        if self.config.sanitize {
            let asan = inkwell::attributes::Attribute::get_named_enum_kind_id("sanitize_address");
            let mut f = self.module.get_first_function();
            while let Some(func) = f {
                if func.count_basic_blocks() > 0 {
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_enum_attribute(asan, 0),
                    );
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_string_attribute("frame-pointer", "all"),
                    );
                }
                f = func.get_next_function();
            }
        }

        // Run LLVM vectorization passes via PassBuilderOptions
        let options = PassBuilderOptions::create();
        options.set_loop_vectorization(true);
        options.set_loop_slp_vectorization(true);
        let pipeline = if self.config.sanitize {
            "default<O3>,asan"
        } else {
            "default<O3>"
        };
        self.module
            .run_passes(pipeline, &target_machine, options)
            .map_err(|e| e.to_string())?;

        target_machine
            .write_to_file(&self.module, FileType::Object, path.as_ref())
            .map_err(|e| e.to_string())?;

        Ok(())
    }
}
