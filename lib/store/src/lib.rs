//! store: URL-addressed object storage with pluggable backends.
//!
//!   store open "file:///srv/acme/uploads"     local directory
//!   store open "gs://acme-invoices/2026"      GCS bucket + prefix (store_gcs)
//!   store open_binding "invoices"             $SERVICE_BINDING_ROOT/invoices/
//!
//! The core validates keys, computes CRC32C, and dispatches to the backend
//! registered for the URL scheme. Backends register at startup through the
//! component init mechanism (the file backend is built in).

mod binding;
pub mod crc32c;
mod ffi;
mod file;

#[cfg(test)]
extern crate llm_memory;
#[cfg(test)]
extern crate llm_tasks;
use std::sync::{Arc, Mutex, OnceLock};

pub use binding::store_open_binding;
pub use ffi::{
    store_delete, store_get_bytes, store_get_file, store_get_range, store_get_range_at,
    store_get_tail, store_list, store_next_chunk, store_open, store_put_bytes, store_put_file,
    store_read_at, store_read_tail, store_reader, store_reader_generation, store_reader_size,
    store_signed_url, store_stat,
};

#[derive(Debug, Clone)]
pub struct StoreError {
    pub code: i32,
    pub msg: String,
}

impl StoreError {
    pub fn new(code: i32, msg: impl Into<String>) -> Self {
        StoreError { code, msg: msg.into() }
    }
}

pub enum PutSource<'a> {
    Spool(i64),
    Bytes(&'a [u8]),
}

pub trait StoreBackend: Send + Sync {
    fn scheme(&self) -> &'static str;
    fn put(&self, key: &str, src: PutSource<'_>, ctype: &str, crc: u32) -> Result<(), StoreError>;
    fn get(
        &self,
        key: &str,
        offset: i64,
        len: i64,
        max: i64,
        generation: Option<&str>,
    ) -> Result<Vec<u8>, StoreError>;
    fn stat(&self, key: &str) -> Result<String, StoreError>;
    fn list(&self, prefix: &str, token: &str, max: i64) -> Result<String, StoreError>;
    fn delete(&self, key: &str) -> Result<(), StoreError>;
    fn signed_url(&self, _key: &str, _method: &str, _expires_s: i64) -> Result<String, StoreError> {
        Err(StoreError::new(
            501,
            format!("store: the {} backend cannot sign URLs", self.scheme()),
        ))
    }
}

pub type BackendOpener = fn(&str) -> Result<Arc<dyn StoreBackend>, StoreError>;

fn backends() -> &'static Mutex<Vec<(&'static str, BackendOpener)>> {
    static REG: OnceLock<Mutex<Vec<(&'static str, BackendOpener)>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(vec![("file", file::open_backend)]))
}

pub fn register_backend(scheme: &'static str, open: BackendOpener) {
    let mut reg = backends().lock().unwrap_or_else(|e| e.into_inner());
    for slot in reg.iter_mut() {
        if slot.0 == scheme {
            slot.1 = open;
            return;
        }
    }
    reg.push((scheme, open));
}

pub(crate) fn find_backend(scheme: &str) -> Option<BackendOpener> {
    let reg = backends().lock().unwrap_or_else(|e| e.into_inner());
    reg.iter().rev().find(|&&(s, _)| s == scheme).map(|&(_, f)| f)
}
