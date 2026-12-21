//! Core database dispatcher, driver registry, driver v2 NULL sentinel,
//! typed parameter extraction, `DbRows` SoA result builder, and service-binding
//! URL construction.

#[cfg(test)]
extern crate llm_memory;

mod binding;
mod ffi;
mod params;
pub mod plugin;
mod rows;

pub use binding::llm_db_connect_binding;
pub use ffi::{
    db_connect, db_connect_binding, db_error, db_exec, db_find_driver, db_get, db_insert,
    db_is_null, db_null, db_param, db_query, db_register_driver, llm_db_connect, llm_db_error,
    llm_db_exec, llm_db_is_null, llm_db_null, llm_db_query, llm_db_wrap, llm_drop_db,
    register_rust_driver, with_rust_conn, wrap_rust_conn,
};
pub use plugin::{db_load_driver, llm_db_load_driver, llm_db_load_driver_cstr, llm_db_unload_plugins};
pub use params::{DbConn, DbDriver, DbError, DbParam, DbParams};
pub use rows::{
    count_csv_fields, db_rows_abort, db_rows_add, db_rows_finish, db_rows_init,
    parse_csv_col_types, RowsBuilder,
};
