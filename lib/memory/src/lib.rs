//! Core memory management, atomic reference counting, exact runtime value
//! tagging, component type registry, and SoA adopted-cell tracking.
//!
//! Every heap object allocated via `llm_rt_alloc` is tracked in a 64-shard
//! `LiveRegistry` (indexed by pointer hash, protected by per-shard `RwLock`)
//! alongside its `LlmRtHeader` (`magic`, `type`, atomic `ref_cnt`).
//!
//! Because `llm_drop`, `llm_dup`, `llm_rt_header`, `llm_rt_is_type`, and
//! `llm_rt_probe` consult `LiveRegistry` first, arbitrary 64-bit integers
//! (including file descriptors, large money amounts, and `f64` bit patterns)
//! are never dereferenced and no `process_vm_readv` / `mach_vm_read_overwrite`
//! memory probes are needed.
//!
//! Compiler-emitted string constants register their payload pointers once at
//! startup via `llm_rt_register_static_strs` into a zero-allocation intrusive
//! linked list so `db_param_kind` recognizes string literals exactly.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

pub type DropFn = extern "C" fn(obj: c_long);

const LLM_RT_MAGIC: u32 = 0x4C4C_4D52;
const LLM_RT_IMMORTAL: u32 = 0xFFFF_FFFF;
const LLM_RT_PREFIX: usize = 16;

pub const RT_TYPE_RAW: u32 = 0;
pub const RT_TYPE_STRING: u32 = 1;
pub const RT_TYPE_JSON: u32 = 2;
pub const RT_TYPE_SOCKET: u32 = 3;
pub const RT_TYPE_DB: u32 = 4;
pub const RT_TYPE_FILE: u32 = 5;
pub const RT_TYPE_TLS_CONFIG: u32 = 6;
pub const RT_TYPE_TLS_CTX: u32 = 7;
pub const RT_TYPE_CRYPTO_KEY: u32 = 8;
pub const RT_TYPE_BYTES: u32 = 9;
const RT_TYPE_FIRST_DYNAMIC: usize = 64;
const RT_TYPE_MAX: usize = 256;

#[inline]
pub fn maybe_ptr(v: i64) -> bool {
    (v as usize) >= llm_ptr_floor.load(Ordering::Relaxed)
}

#[inline]
unsafe fn cstr_bytes<'a>(p: *const c_char) -> Option<&'a [u8]> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_bytes())
    }
}

/// Kept exported for C tests (`core_abi_test.c`) and remaining C runtime
/// callers (`io.c`, `http_server.c`, `errors.c`). Value classification and
/// refcounting no longer depend on this heuristic.
#[no_mangle]
pub static llm_ptr_floor: AtomicUsize = AtomicUsize::new(65536);

#[repr(C)]
pub struct LlmRtHeader {
    pub magic: u32,
    pub ty: u32,
    pub ref_cnt: AtomicU32,
}

#[cfg(not(any(test, feature = "stubs")))]
extern "C" {
    fn llm_drop_json(s: c_long);
    fn llm_drop_socket(s: c_long);
    fn llm_drop_db(s: c_long);
}

// ------------------------------------------------------------ exact live object table

const NUM_SHARDS: usize = 64;
const INLINE_CAP: usize = 8;

/// Open-addressing hash table per shard. Keeps up to `INLINE_CAP` entries
/// inline (zero heap allocations for small/medium programs) and frees its
/// overflow `Vec` as soon as `live` returns to 0 so Valgrind sees 0 bytes in
/// use at exit.
struct ShardTable {
    inline: [(usize, u32); INLINE_CAP],
    inline_len: usize,
    overflow: Vec<(usize, u32)>,
    live: usize,
    tombstones: usize,
}

impl ShardTable {
    const fn new() -> Self {
        ShardTable {
            inline: [(0, 0); INLINE_CAP],
            inline_len: 0,
            overflow: Vec::new(),
            live: 0,
            tombstones: 0,
        }
    }

    #[inline]
    fn hash(ptr: usize) -> usize {
        // Splitmix-style bit mix for 16-byte aligned pointers.
        let mut x = (ptr >> 4) as u64;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (x ^ (x >> 31)) as usize
    }

    fn get(&self, ptr: usize) -> Option<u32> {
        if ptr <= 1 {
            return None;
        }
        if self.overflow.is_empty() {
            for &(k, ty) in &self.inline[..self.inline_len] {
                if k == ptr {
                    return Some(ty);
                }
            }
            return None;
        }
        let mask = self.overflow.len() - 1;
        let mut idx = Self::hash(ptr) & mask;
        loop {
            let (k, ty) = self.overflow[idx];
            if k == ptr {
                return Some(ty);
            }
            if k == 0 {
                return None;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn rehash(&mut self, new_cap: usize) {
        let mut next = vec![(0usize, 0u32); new_cap];
        let mask = new_cap - 1;
        for &(k, ty) in &self.overflow {
            if k > 1 {
                let mut idx = Self::hash(k) & mask;
                while next[idx].0 != 0 {
                    idx = (idx + 1) & mask;
                }
                next[idx] = (k, ty);
            }
        }
        self.overflow = next;
        self.tombstones = 0;
    }

    fn insert(&mut self, ptr: usize, ty: u32) {
        debug_assert!(ptr > 1);
        if self.overflow.is_empty() {
            for entry in &mut self.inline[..self.inline_len] {
                if entry.0 == ptr {
                    entry.1 = ty;
                    return;
                }
            }
            if self.inline_len < INLINE_CAP {
                self.inline[self.inline_len] = (ptr, ty);
                self.inline_len += 1;
                self.live += 1;
                return;
            }
            // Spill to overflow open-addressing table.
            self.overflow = vec![(0usize, 0u32); 32];
            let mask = 31;
            for &(k, t) in &self.inline[..self.inline_len] {
                let mut idx = Self::hash(k) & mask;
                while self.overflow[idx].0 != 0 {
                    idx = (idx + 1) & mask;
                }
                self.overflow[idx] = (k, t);
            }
            self.inline_len = 0;
            self.tombstones = 0;
        }

        if (self.live + self.tombstones + 1) * 10 >= self.overflow.len() * 7 {
            let target = (self.live * 2).next_power_of_two().max(32);
            self.rehash(target);
        }
        let mask = self.overflow.len() - 1;
        let mut idx = Self::hash(ptr) & mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let (k, _) = self.overflow[idx];
            if k == ptr {
                self.overflow[idx].1 = ty;
                return;
            }
            if k == 1 && first_tomb.is_none() {
                first_tomb = Some(idx);
            } else if k == 0 {
                let slot = match first_tomb {
                    Some(t) => {
                        self.tombstones -= 1;
                        t
                    }
                    None => idx,
                };
                self.overflow[slot] = (ptr, ty);
                self.live += 1;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn remove(&mut self, ptr: usize) -> Option<u32> {
        if ptr <= 1 {
            return None;
        }
        if self.overflow.is_empty() {
            for i in 0..self.inline_len {
                if self.inline[i].0 == ptr {
                    let ty = self.inline[i].1;
                    self.inline_len -= 1;
                    self.inline[i] = self.inline[self.inline_len];
                    self.live -= 1;
                    return Some(ty);
                }
            }
            return None;
        }
        let mask = self.overflow.len() - 1;
        let mut idx = Self::hash(ptr) & mask;
        loop {
            let (k, ty) = self.overflow[idx];
            if k == ptr {
                self.overflow[idx] = (1, 0);
                self.live -= 1;
                self.tombstones += 1;
                if self.live == 0 {
                    // Release backing memory when shard becomes empty (Valgrind 0-byte exit).
                    self.overflow = Vec::new();
                    self.tombstones = 0;
                }
                return Some(ty);
            }
            if k == 0 {
                return None;
            }
            idx = (idx + 1) & mask;
        }
    }
}

#[repr(align(64))]
struct AlignedShard(RwLock<ShardTable>);

const NEW_SHARD: AlignedShard = AlignedShard(RwLock::new(ShardTable::new()));
static LIVE: [AlignedShard; NUM_SHARDS] = [NEW_SHARD; NUM_SHARDS];

#[inline]
fn shard_of(ptr: usize) -> &'static RwLock<ShardTable> {
    let idx = ((ptr >> 4) ^ (ptr >> 12)) & (NUM_SHARDS - 1);
    &LIVE[idx].0
}

// ------------------------------------------------------------ static string table

/// Intrusive node emitted in `.data` by `CodeGen::emit_static_str_registration`
/// (zero heap allocation).
#[repr(C)]
pub struct StaticStrNode {
    pub next: *mut StaticStrNode,
    pub ptrs: *const c_long,
    pub len: usize,
    pub min_addr: usize,
    pub max_addr: usize,
}

static G_STATIC_STRS: AtomicPtr<StaticStrNode> = AtomicPtr::new(std::ptr::null_mut());

#[no_mangle]
pub extern "C" fn llm_rt_register_static_strs(node: *mut StaticStrNode) {
    if node.is_null() {
        return;
    }
    unsafe {
        let len = (*node).len;
        let ptrs = (*node).ptrs;
        if len == 0 || ptrs.is_null() {
            return;
        }
        let mut min_a = usize::MAX;
        let mut max_a = 0usize;
        for i in 0..len {
            let p = *ptrs.add(i) as usize;
            if p < min_a {
                min_a = p;
            }
            if p > max_a {
                max_a = p;
            }
        }
        (*node).min_addr = min_a;
        (*node).max_addr = max_a;
        let mut head = G_STATIC_STRS.load(Ordering::Acquire);
        loop {
            (*node).next = head;
            match G_STATIC_STRS.compare_exchange_weak(
                head,
                node,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(h) => head = h,
            }
        }
    }
}

pub fn rt_is_static_str(v: c_long) -> bool {
    let addr = v as usize;
    if addr == 0 {
        return false;
    }
    let mut cur = G_STATIC_STRS.load(Ordering::Acquire);
    while !cur.is_null() {
        unsafe {
            let n = &*cur;
            if addr >= n.min_addr && addr <= n.max_addr {
                for i in 0..n.len {
                    if *n.ptrs.add(i) == v {
                        return true;
                    }
                }
            }
            cur = n.next;
        }
    }
    false
}

#[no_mangle]
pub extern "C" fn llm_rt_is_static_str(v: c_long) -> c_int {
    c_int::from(rt_is_static_str(v))
}

/// Registers an immortal static runtime object (such as the DB NULL sentinel)
/// in `LiveRegistry` so `llm_rt_header` / `llm_rt_probe` / `llm_rt_is_type`
/// recognize it without dereferencing unmapped memory.
pub fn rt_register_immortal(ptr: *const c_void, ty: u32) {
    let addr = ptr as usize;
    if addr <= 1 {
        return;
    }
    let mut g = shard_of(addr).write().unwrap_or_else(|e| e.into_inner());
    g.insert(addr, ty);
}

#[no_mangle]
pub extern "C" fn llm_rt_register_immortal(ptr: *const c_void, ty: c_uint) {
    rt_register_immortal(ptr, ty);
}

// ------------------------------------------------------------ open type registry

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

static BUILTIN_NAMES: [&CStr; 10] = [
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

// ------------------------------------------------------------ probes & allocation

pub fn rt_probe(v: c_long) -> Option<u32> {
    let addr = v as usize;
    if addr <= 1 {
        return None;
    }
    let g = shard_of(addr).read().unwrap_or_else(|e| e.into_inner());
    g.get(addr)
}

/// Atomically checks whether `v` is a live runtime object and, if so, acquires
/// a reference while holding the shard read lock. Returns `Some((ty, needs_drop))`
/// where `needs_drop` is `false` for immortal objects and `true` when the caller
/// now owns one reference to release via [`drop_val`].
pub fn rt_probe_and_dup(v: c_long) -> Option<(u32, bool)> {
    let addr = v as usize;
    if addr <= 1 {
        return None;
    }
    let g = shard_of(addr).read().unwrap_or_else(|e| e.into_inner());
    let ty = g.get(addr)?;
    let header = header_ptr(addr) as *const LlmRtHeader;
    // SAFETY: `addr` is in `LiveRegistry` and we hold the shard read lock, so
    // `llm_drop` cannot remove or free the header until we drop `g`.
    unsafe {
        let mut rc = (*header).ref_cnt.load(Ordering::Acquire);
        loop {
            if rc == LLM_RT_IMMORTAL {
                return Some((ty, false));
            }
            if rc == 0 {
                // Object is currently tearing down in `llm_drop`.
                return None;
            }
            match (*header).ref_cnt.compare_exchange_weak(
                rc,
                rc + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some((ty, true)),
                Err(cur) => rc = cur,
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_rt_probe(v: c_long) -> c_int {
    match rt_probe(v) {
        Some(ty) => ty as c_int,
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn llm_rt_header(v: c_long) -> *mut LlmRtHeader {
    let addr = v as usize;
    if addr <= 1 {
        return std::ptr::null_mut();
    }
    let g = shard_of(addr).read().unwrap_or_else(|e| e.into_inner());
    if g.get(addr).is_some() {
        (addr - size_of::<LlmRtHeader>()) as *mut LlmRtHeader
    } else {
        std::ptr::null_mut()
    }
}

pub fn rt_is_type(v: c_long, ty: u32) -> bool {
    rt_probe(v) == Some(ty)
}

#[no_mangle]
pub extern "C" fn llm_rt_is_type(v: c_long, ty: c_uint) -> c_int {
    c_int::from(rt_is_type(v, ty))
}

#[inline]
fn header_ptr(addr: usize) -> *mut LlmRtHeader {
    (addr - size_of::<LlmRtHeader>()) as *mut LlmRtHeader
}

pub fn rt_alloc(size: usize, ty: u32) -> *mut c_void {
    let Some(total) = LLM_RT_PREFIX.checked_add(size) else {
        return std::ptr::null_mut();
    };
    // SAFETY: allocates `LLM_RT_PREFIX + size` bytes and initializes the `LlmRtHeader` prefix.
    let payload = unsafe {
        let base = libc::malloc(total) as *mut u8;
        if base.is_null() {
            return std::ptr::null_mut();
        }
        let payload = base.add(LLM_RT_PREFIX);
        let header = header_ptr(payload as usize);
        (*header).magic = LLM_RT_MAGIC;
        (*header).ty = ty;
        (*header).ref_cnt = AtomicU32::new(1);
        payload
    };
    let addr = payload as usize;
    {
        let mut g = shard_of(addr).write().unwrap_or_else(|e| e.into_inner());
        g.insert(addr, ty);
    }
    payload as *mut c_void
}

#[no_mangle]
pub extern "C" fn llm_rt_alloc(size: usize, ty: c_uint) -> *mut c_void {
    rt_alloc(size, ty)
}

pub fn alloc_string_bytes(bytes: &[u8]) -> *mut c_char {
    let Some(alloc_len) = bytes.len().checked_add(1) else {
        return std::ptr::null_mut();
    };
    let p = rt_alloc(alloc_len, RT_TYPE_STRING) as *mut u8;
    if p.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `p` is a writable buffer of `bytes.len() + 1` bytes.
    unsafe {
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
}

#[no_mangle]
pub extern "C" fn llm_rt_strdup(s: *const c_char) -> *mut c_char {
    // SAFETY: `s` is null or a valid NUL-terminated C string.
    let Some(bytes) = (unsafe { cstr_bytes(s) }) else {
        return std::ptr::null_mut();
    };
    alloc_string_bytes(bytes)
}

#[no_mangle]
pub extern "C" fn llm_alloc(size: c_long) -> *mut c_void {
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let alloc_sz = if size > 0 { size as usize } else { 1 };
    // SAFETY: allocates 64-byte aligned memory and zeroes `size` bytes on success.
    unsafe {
        if size < 0 || libc::posix_memalign(&mut ptr, 64, alloc_sz) != 0 {
            eprintln!(
                "llmlang: out of memory allocating a shape instance ({} bytes)",
                size
            );
            std::process::abort();
        }
        if size > 0 {
            std::ptr::write_bytes(ptr as *mut u8, 0, size as usize);
        }
    }
    ptr
}

// ------------------------------------------------------------ dup & drop

pub fn dup(s: c_long) -> c_long {
    let addr = s as usize;
    if addr <= 1 {
        return s;
    }
    let g = shard_of(addr).read().unwrap_or_else(|e| e.into_inner());
    if g.get(addr).is_some() {
        let header = (addr - size_of::<LlmRtHeader>()) as *const LlmRtHeader;
        unsafe {
            if (*header).ref_cnt.load(Ordering::Relaxed) != LLM_RT_IMMORTAL {
                (*header).ref_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    s
}

#[no_mangle]
pub extern "C" fn llm_dup(s: c_long) -> c_long {
    dup(s)
}

fn lookup_drop_fn(ty: u32) -> Option<DropFn> {
    let t = ty as usize;
    if t >= RT_TYPE_MAX {
        return None;
    }
    let reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    reg.entries[t].drop_fn
}

pub fn drop_val(s: c_long) {
    let addr = s as usize;
    if addr <= 1 {
        return;
    }
    let ty = {
        let g = shard_of(addr).read().unwrap_or_else(|e| e.into_inner());
        let Some(ty) = g.get(addr) else {
            return;
        };
        let header = (addr - size_of::<LlmRtHeader>()) as *const LlmRtHeader;
        unsafe {
            if (*header).ref_cnt.load(Ordering::Relaxed) == LLM_RT_IMMORTAL {
                return;
            }
            if (*header).ref_cnt.fetch_sub(1, Ordering::AcqRel) != 1 {
                return;
            }
        }
        ty
    };

    // Remove under write lock before running destructor or freeing so no
    // concurrent reader can observe freed memory and malloc address reuse
    // cannot collide with this entry.
    {
        let mut g = shard_of(addr).write().unwrap_or_else(|e| e.into_inner());
        g.remove(addr);
    }

    let header = (addr - size_of::<LlmRtHeader>()) as *mut LlmRtHeader;
    unsafe {
        (*header).magic = 0;
    }

    match ty {
        RT_TYPE_JSON => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_json(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_SOCKET => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_socket(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_FILE => unsafe {
            let fp_slot = addr as *mut *mut libc::FILE;
            if !(*fp_slot).is_null() {
                libc::fclose(*fp_slot);
                *fp_slot = std::ptr::null_mut();
            }
        },
        RT_TYPE_TLS_CONFIG | RT_TYPE_TLS_CTX | RT_TYPE_CRYPTO_KEY => {
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_DB => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_db(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_STRING | RT_TYPE_RAW | RT_TYPE_BYTES => {}
        _ => {
            if (ty as usize) >= RT_TYPE_FIRST_DYNAMIC && (ty as usize) < RT_TYPE_MAX {
                if let Some(f) = lookup_drop_fn(ty) {
                    f(s);
                }
            }
        }
    }

    unsafe {
        libc::free((addr - LLM_RT_PREFIX) as *mut c_void);
    }
}

#[no_mangle]
pub extern "C" fn llm_drop(s: c_long) {
    drop_val(s);
}

// ------------------------------------------------------------ SoA adopted cells

struct AdoptedEntry {
    instance: usize,
    vals: Vec<c_long>,
}

const ADOPT_SHARDS: usize = 64;
#[repr(align(64))]
struct AlignedAdoptShard(Mutex<Vec<AdoptedEntry>>);
const NEW_ADOPT: AlignedAdoptShard = AlignedAdoptShard(Mutex::new(Vec::new()));
static ADOPTED: [AlignedAdoptShard; ADOPT_SHARDS] = [NEW_ADOPT; ADOPT_SHARDS];
static ADOPTED_LIVE: AtomicIsize = AtomicIsize::new(0);

#[inline]
fn adopt_shard_of(inst: usize) -> &'static Mutex<Vec<AdoptedEntry>> {
    let idx = ((inst >> 4) ^ (inst >> 14)) & (ADOPT_SHARDS - 1);
    &ADOPTED[idx].0
}

pub fn soa_adopt_slice(inst: usize, slice: &[c_long]) {
    if inst == 0 || slice.is_empty() {
        return;
    }
    let mut bucket = adopt_shard_of(inst).lock().unwrap_or_else(|e| e.into_inner());
    for entry in bucket.iter_mut() {
        if entry.instance == inst {
            entry.vals.extend_from_slice(slice);
            return;
        }
    }
    bucket.push(AdoptedEntry {
        instance: inst,
        vals: slice.to_vec(),
    });
    ADOPTED_LIVE.fetch_add(1, Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn llm_soa_adopt_cells(instance: *mut c_void, vals: *const c_long, n: c_long) {
    if instance.is_null() || vals.is_null() || n <= 0 {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(vals, n as usize) };
    soa_adopt_slice(instance as usize, slice);
}

#[no_mangle]
pub extern "C" fn llm_soa_adopt(instance: c_long, val: c_long) {
    soa_adopt_slice(instance as usize, &[val]);
}

pub fn soa_adopted_sorted(inst: usize) -> Vec<c_long> {
    if inst == 0 || ADOPTED_LIVE.load(Ordering::Relaxed) == 0 {
        return Vec::new();
    }
    let mut copy: Vec<c_long> = {
        let bucket = adopt_shard_of(inst).lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = bucket.iter().find(|e| e.instance == inst) else {
            return Vec::new();
        };
        entry.vals.clone()
    };
    copy.sort_unstable();
    copy
}

#[no_mangle]
pub extern "C" fn llm_soa_adopted_sorted(instance: *mut c_long, out: *mut *mut c_long) -> c_long {
    if !out.is_null() {
        unsafe { *out = std::ptr::null_mut() };
    }
    if instance.is_null() || out.is_null() {
        return 0;
    }
    let copy = soa_adopted_sorted(instance as usize);
    if copy.is_empty() {
        return 0;
    }
    let buf = unsafe { libc::malloc(copy.len() * size_of::<c_long>()) as *mut c_long };
    if buf.is_null() {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(copy.as_ptr(), buf, copy.len());
        *out = buf;
    }
    copy.len() as c_long
}

fn release_adopted(inst: usize) {
    if ADOPTED_LIVE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let found = {
        let mut bucket = adopt_shard_of(inst).lock().unwrap_or_else(|e| e.into_inner());
        let pos = bucket.iter().position(|e| e.instance == inst);
        pos.map(|idx| {
            let entry = bucket.swap_remove(idx);
            if bucket.is_empty() {
                // Drop Vec capacity so Valgrind sees 0 bytes in use at exit.
                *bucket = Vec::new();
            }
            ADOPTED_LIVE.fetch_sub(1, Ordering::Relaxed);
            entry.vals
        })
    };
    if let Some(vals) = found {
        for v in vals {
            drop_val(v);
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_drop_soa(instance: *mut c_long, field_count: c_long) {
    let addr = instance as usize;
    if !maybe_ptr(addr as i64) {
        return;
    }
    release_adopted(addr);
    // SAFETY: `instance` is a live SoA array `[count, col_0..]` whose columns and header were `malloc`'d.
    unsafe {
        for i in 0..(field_count.max(0) as usize) {
            let col = *instance.add(i + 1);
            if maybe_ptr(col as i64) {
                libc::free(col as *mut c_void);
            }
        }
        libc::free(instance as *mut c_void);
    }
}

const BYTES_HDR_SIZE: usize = size_of::<usize>();

struct DropGuard(c_long);
impl Drop for DropGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            drop_val(self.0);
        }
    }
}

fn with_arg_slice<R>(v: i64, allow_bytes: bool, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if let Some((ty, owned)) = rt_probe_and_dup(v as c_long) {
        let _guard = if owned { Some(DropGuard(v as c_long)) } else { None };
        let slice = match ty {
            RT_TYPE_BYTES if allow_bytes => {
                // SAFETY: `v` is a live `RT_TYPE_BYTES` payload `[len: usize][data]` pinned by `_guard`.
                unsafe {
                    let p = v as *const u8;
                    let len = (p as *const usize).read_unaligned();
                    std::slice::from_raw_parts(p.add(BYTES_HDR_SIZE), len)
                }
            }
            RT_TYPE_STRING => {
                // SAFETY: `v` is a live NUL-terminated `RT_TYPE_STRING` pinned by `_guard`.
                unsafe { std::ffi::CStr::from_ptr(v as *const c_char).to_bytes() }
            }
            _ => return None,
        };
        return Some(f(slice));
    }
    if rt_is_static_str(v as c_long) {
        // SAFETY: `v` is a compiler-registered static NUL-terminated string literal.
        let slice = unsafe { std::ffi::CStr::from_ptr(v as *const c_char).to_bytes() };
        return Some(f(slice));
    }
    None
}

/// Safely borrows the bytes of a runtime `Bytes`, runtime `String`, or
/// compiler-registered static string argument, holding a refcount guard for
/// heap values so `v` cannot be freed during `f`. Returns `None` for integers,
/// other runtime handle types, or unregistered addresses.
pub fn with_arg_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    with_arg_slice(v, true, f)
}

/// Safely borrows a runtime `Bytes`, runtime `String`, or static string as UTF-8.
pub fn with_arg_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

/// Safely borrows a runtime `String` or static string as bytes (rejects `Bytes`).
pub fn with_arg_cstr_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    with_arg_slice(v, false, f)
}

/// Safely borrows a runtime `String` or static string as UTF-8 (rejects `Bytes`).
pub fn with_arg_cstr_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_cstr_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_table_inline_spill_and_drain() {
        let mut t = ShardTable::new();
        for i in 1..=200usize {
            let p = i * 16;
            t.insert(p, (i % 10) as u32);
        }
        assert!(!t.overflow.is_empty());
        for i in 1..=200usize {
            assert_eq!(t.get(i * 16), Some((i % 10) as u32));
        }
        assert_eq!(t.get(0xdead_beef), None);
        for i in 1..=200usize {
            assert_eq!(t.remove(i * 16), Some((i % 10) as u32));
        }
        assert_eq!(t.live, 0);
        assert!(t.overflow.is_empty(), "overflow should be freed when empty");
    }

    #[test]
    fn arbitrary_integers_are_never_dereferenced() {
        for v in [0i64, 1, 1500, 65535, 600_000, 0x7fff_1234_5678, i64::MAX, -1] {
            assert_eq!(llm_rt_probe(v as c_long), -1);
            assert!(llm_rt_header(v as c_long).is_null());
            assert_eq!(llm_rt_is_type(v as c_long, RT_TYPE_STRING), 0);
            assert_eq!(llm_dup(v as c_long), v as c_long);
            llm_drop(v as c_long);
        }
    }

    #[test]
    fn multithreaded_refcount_and_alloc_stress() {
        let s = llm_rt_strdup(c"stress-object".as_ptr()) as c_long;
        assert_eq!(llm_rt_probe(s), RT_TYPE_STRING as c_int);
        let mut handles = Vec::new();
        for _ in 0..8 {
            handles.push(std::thread::spawn(move || {
                for _ in 0..50_000 {
                    llm_dup(s);
                    llm_drop(s);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let hdr = llm_rt_header(s);
        assert!(!hdr.is_null());
        unsafe {
            assert_eq!((*hdr).magic, LLM_RT_MAGIC);
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 1);
        }
        llm_drop(s);
        assert_eq!(llm_rt_probe(s), -1);
    }

    #[test]
    fn static_str_registration_lookup() {
        let s1 = b"alpha\0";
        let s2 = b"beta\0";
        let ptrs = [s1.as_ptr() as c_long, s2.as_ptr() as c_long];
        let mut node = StaticStrNode {
            next: std::ptr::null_mut(),
            ptrs: ptrs.as_ptr(),
            len: ptrs.len(),
            min_addr: 0,
            max_addr: 0,
        };
        llm_rt_register_static_strs(&mut node);
        assert_eq!(llm_rt_is_static_str(ptrs[0]), 1);
        assert_eq!(llm_rt_is_static_str(ptrs[1]), 1);
        assert_eq!(llm_rt_is_static_str(600_000), 0);
        // Clean up global list before stack node drops!
        G_STATIC_STRS.store(std::ptr::null_mut(), Ordering::SeqCst);
    }

    #[test]
    fn probe_and_dup_acquires_ref_and_rejects_dropped() {
        let s = alloc_string_bytes(b"hello") as c_long;
        assert_eq!(rt_probe_and_dup(s), Some((RT_TYPE_STRING, true)));
        assert_eq!(rt_probe_and_dup(12345), None);
        drop_val(s);
        assert_eq!(rt_probe(s), Some(RT_TYPE_STRING));
        drop_val(s);
        assert_eq!(rt_probe(s), None);
        assert_eq!(rt_probe_and_dup(s), None);
    }
}
