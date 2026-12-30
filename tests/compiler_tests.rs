#![cfg(feature = "codegen")]

#[path = "compiler/common.rs"]
mod common;
#[path = "compiler/core.rs"]
mod core;
#[path = "compiler/modules_ffi.rs"]
mod modules_ffi;
#[path = "compiler/ownership.rs"]
mod ownership;
#[path = "compiler/parallel_trap.rs"]
mod parallel_trap;
#[path = "compiler/soa_json.rs"]
mod soa_json;
#[path = "compiler/types_shapes.rs"]
mod types_shapes;
#[path = "compiler/fuzz_property.rs"]
mod fuzz_property;
#[path = "compiler/stability_contract.rs"]
mod stability_contract;
#[path = "compiler/compute_hoist.rs"]
mod compute_hoist;
