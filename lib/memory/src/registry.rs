use crate::{cstr_bytes, DropFn};
use std::ffi::{c_char, c_uint, CStr};
use std::sync::Mutex;

pub const RT_TYPE_FIRST_DYNAMIC: usize = 64;
pub const RT_TYPE_MAX: usize = 256;

#[derive(Copy, Clone)]
struct TypeEntry {
    name: [u8; 64],
    has_name: bool,
    drop_fn: Option<DropFn>,
}

impl TypeEntry {
    const fn empty() -> Self {
        TypeEntry {
            name: [0; 64],
            has_name: false,
            drop_fn: None,
        }
    }

    fn set_name(&mut self, s: &[u8]) {
        let n = s.len().min(self.name.len() - 1);
        self.name[..n].copy_from_slice(&s[..n]);
        self.name[n] = 0;
        self.has_name = true;
    }

    fn name_bytes(&self) -> &[u8] {
        let len = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.name.len());
        &self.name[..len]
    }
}

struct TypeRegistry {
    entries: [TypeEntry; RT_TYPE_MAX],
    next_type: usize,
}

impl TypeRegistry {
    const fn new() -> Self {
        TypeRegistry {
            entries: [TypeEntry::empty(); RT_TYPE_MAX],
            next_type: RT_TYPE_FIRST_DYNAMIC,
        }
    }
}

static TYPES: Mutex<TypeRegistry> = Mutex::new(TypeRegistry::new());

static BUILTIN_NAMES: [&CStr; 11] = [
    c"raw",
    c"string",
    c"json",
    c"socket",
    c"db",
    c"file",
    c"tls_config",
    c"tls_ctx",
    c"crypto_key",
    c"bytes",
    c"soa",
];

#[no_mangle]
pub extern "C" fn llm_rt_set_builtin_drop(ty: c_uint, name: *const c_char, drop_fn: Option<DropFn>) {
    let t = ty as usize;
    if t == 0 || t >= RT_TYPE_FIRST_DYNAMIC {
        return;
    }
    let mut reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if !reg.entries[t].has_name {
        // SAFETY: `name` is null or a valid NUL-terminated C string.
        if let Some(bytes) = unsafe { cstr_bytes(name) } {
            reg.entries[t].set_name(bytes);
        }
    }
    reg.entries[t].drop_fn = drop_fn;
}

pub fn rt_register_type_bytes(bytes: &[u8], drop_fn: Option<DropFn>) -> u32 {
    let mut reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    for t in RT_TYPE_FIRST_DYNAMIC..reg.next_type {
        if reg.entries[t].has_name && reg.entries[t].name_bytes() == bytes {
            return t as u32;
        }
    }
    if reg.next_type >= RT_TYPE_MAX {
        eprintln!(
            "llmlang runtime: type registry full, cannot register '{}'",
            String::from_utf8_lossy(bytes)
        );
        std::process::abort();
    }
    let t = reg.next_type;
    reg.next_type += 1;
    reg.entries[t].set_name(bytes);
    reg.entries[t].drop_fn = drop_fn;
    t as u32
}

#[no_mangle]
pub extern "C" fn llm_rt_register_type(name: *const c_char, drop_fn: Option<DropFn>) -> c_uint {
    // SAFETY: `name` is null or a valid NUL-terminated C string.
    let bytes = unsafe { cstr_bytes(name) }.unwrap_or(&[]);
    rt_register_type_bytes(bytes, drop_fn) as c_uint
}

#[no_mangle]
pub extern "C" fn llm_rt_type_name(ty: c_uint) -> *const c_char {
    let t = ty as usize;
    if t < BUILTIN_NAMES.len() {
        return BUILTIN_NAMES[t].as_ptr();
    }
    let reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if t < RT_TYPE_MAX && reg.entries[t].has_name {
        // Entries are append-only in static storage and never overwritten.
        return reg.entries[t].name.as_ptr() as *const c_char;
    }
    c"unknown".as_ptr()
}

pub(crate) fn lookup_drop_fn(ty: u32) -> Option<DropFn> {
    let t = ty as usize;
    if t >= RT_TYPE_MAX {
        return None;
    }
    let reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    reg.entries[t].drop_fn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_registry_is_idempotent_and_returns_unknown_for_unregistered() {
        let id1 = rt_register_type_bytes(b"unit_widget", None);
        let id2 = rt_register_type_bytes(b"unit_widget", None);
        assert_eq!(id1, id2);
        assert!(id1 as usize >= RT_TYPE_FIRST_DYNAMIC);
        let name = unsafe { CStr::from_ptr(llm_rt_type_name(id1)).to_str().unwrap() };
        assert_eq!(name, "unit_widget");

        let unk = unsafe { CStr::from_ptr(llm_rt_type_name(9999)).to_str().unwrap() };
        assert_eq!(unk, "unknown");
        assert!(lookup_drop_fn(9999).is_none());
    }
}
