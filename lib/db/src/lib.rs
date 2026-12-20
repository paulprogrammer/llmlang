//! Core database dispatcher, driver registry, driver v2 NULL sentinel,
//! typed parameter extraction, `DbRows` SoA result builder, and service-binding
//! URL construction.

use llm_rt_sys as rt;
use llm_rt_sys::raw::{DatabaseDriver, DbRows};

#[cfg(test)]
extern crate llm_memory;
use std::any::Any;
use std::ffi::{c_char, c_int, c_long, c_void, CString};
use std::fs;
use std::marker::PhantomData;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

const LLM_RT_MAGIC: u32 = 0x4C4C_4D52;
const LLM_RT_IMMORTAL: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct LlmRtHeader {
    magic: u32,
    ty: u32,
    ref_cnt: AtomicU32,
}

#[repr(C)]
struct NullSentinel {
    header: LlmRtHeader,
    text: [u8; 4],
}

/// The NULL sentinel: laid out identically to an `llm_rt_alloc`'d string so
/// text code that ignores NULL sees `""`, and `llm_dup`/`llm_drop` skip it.
static G_NULL: NullSentinel = NullSentinel {
    header: LlmRtHeader {
        magic: LLM_RT_MAGIC,
        ty: rt::RT_TYPE_STRING,
        ref_cnt: AtomicU32::new(LLM_RT_IMMORTAL),
    },
    text: [0, 0, 0, 0],
};

// ------------------------------------------------------------ safe Rust driver API

#[derive(Debug, Clone)]
pub struct DbError {
    pub code: i32,
    pub msg: String,
}

impl DbError {
    pub fn new(code: i32, msg: impl Into<String>) -> Self {
        DbError { code, msg: msg.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbParam {
    Null,
    Int(i64),
    Text(String),
    Bytes(Vec<u8>),
}

pub struct DbParams<'a>(DbParamsInner<'a>);

enum DbParamsInner<'a> {
    Absent,
    Empty,
    Soa { view: rt::SoaView, row: usize },
    _Marker(PhantomData<&'a ()>),
}

impl<'a> DbParams<'a> {
    pub fn empty() -> Self {
        DbParams(DbParamsInner::Empty)
    }

    pub fn from_soa(params_soa: i64) -> Self {
        // SAFETY: `params_soa` is either 0 or a live `RT_TYPE_SOA` instance.
        match unsafe { rt::SoaView::from_raw(params_soa) } {
            Some(view) => DbParams(DbParamsInner::Soa { view, row: 0 }),
            None => DbParams(DbParamsInner::Absent),
        }
    }

    pub fn from_soa_row(view: rt::SoaView, row: usize) -> Self {
        DbParams(DbParamsInner::Soa { view, row })
    }

    pub fn is_absent(&self) -> bool {
        matches!(self.0, DbParamsInner::Absent)
    }

    pub fn get(&self, i: usize) -> DbParam {
        let DbParamsInner::Soa { view, row } = self.0 else {
            return DbParam::Int(0);
        };
        if i >= view.nfields() || row >= view.len() {
            return DbParam::Int(0);
        }
        // SAFETY: `i < view.nfields()` and `row < view.len()`.
        let v = unsafe { view.cell(i, row) };
        if llm_db_is_null(v) != 0 {
            return DbParam::Null;
        }
        match view.col_type(i) {
            rt::SOA_COL_BYTES => {
                if v == 0 {
                    DbParam::Null
                } else {
                    rt::arg_bytes_vec(v as i64)
                        .map(DbParam::Bytes)
                        .unwrap_or(DbParam::Null)
                }
            }
            rt::SOA_COL_STR => {
                if v == 0 {
                    DbParam::Null
                } else {
                    rt::with_arg_cstr_bytes(v as i64, |b| {
                        String::from_utf8_lossy(b).into_owned()
                    })
                    .map(DbParam::Text)
                    .unwrap_or(DbParam::Null)
                }
            }
            _ => DbParam::Int(v as i64),
        }
    }
}

const CELL_NULL: u8 = 0;
const CELL_INT: u8 = 1;
const CELL_STR: u8 = 2;
const CELL_BYTES: u8 = 3;

/// Safe RAII builder for SoA query results (`[count, col_0, ...]`).
/// Drops all owned cell values automatically if aborted before [`RowsBuilder::finish`].
pub struct RowsBuilder {
    declared_types: Vec<u8>,
    nfields: usize,
    count: usize,
    cells: Vec<c_long>,
    cell_kinds: Vec<u8>,
    owned: Vec<c_long>,
}

impl RowsBuilder {
    pub fn new(nfields: usize) -> Self {
        RowsBuilder {
            declared_types: vec![rt::SOA_COL_INT; nfields],
            nfields,
            count: 0,
            cells: Vec::new(),
            cell_kinds: Vec::new(),
            owned: Vec::new(),
        }
    }

    pub fn new_typed(fields_csv: &str) -> Self {
        let declared_types = parse_csv_col_types(fields_csv);
        let nfields = declared_types.len();
        RowsBuilder {
            declared_types,
            nfields,
            count: 0,
            cells: Vec::new(),
            cell_kinds: Vec::new(),
            owned: Vec::new(),
        }
    }

    #[inline]
    pub fn nfields(&self) -> usize {
        self.nfields
    }

    #[inline]
    pub fn push_null(&mut self) {
        self.cells.push(llm_db_null());
        self.cell_kinds.push(CELL_NULL);
    }

    #[inline]
    pub fn push_int(&mut self, v: i64) {
        self.cells.push(v as c_long);
        self.cell_kinds.push(CELL_INT);
    }

    #[inline]
    pub fn push_text(&mut self, s: &str) {
        let v = rt::new_string(s) as c_long;
        self.cells.push(v);
        self.cell_kinds.push(CELL_STR);
        if v != 0 {
            self.owned.push(v);
        }
    }

    #[inline]
    pub fn push_text_bytes(&mut self, b: &[u8]) {
        let cut = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        let v = rt::new_string_bytes(&b[..cut]) as c_long;
        self.cells.push(v);
        self.cell_kinds.push(CELL_STR);
        if v != 0 {
            self.owned.push(v);
        }
    }

    #[inline]
    pub fn push_bytes(&mut self, b: &[u8]) {
        let v = rt::new_bytes(b) as c_long;
        self.cells.push(v);
        self.cell_kinds.push(CELL_BYTES);
        if v != 0 {
            self.owned.push(v);
        }
    }

    #[inline]
    pub fn end_row(&mut self) {
        self.count += 1;
        debug_assert_eq!(self.cells.len(), self.count * self.nfields);
    }

    pub fn finish(mut self) -> i64 {
        let mut col_types = Vec::with_capacity(self.nfields);
        for c in 0..self.nfields {
            let mut has_int = false;
            let mut has_str = false;
            let mut has_bytes = false;
            for r in 0..self.count {
                match self.cell_kinds[r * self.nfields + c] {
                    CELL_INT => has_int = true,
                    CELL_STR => has_str = true,
                    CELL_BYTES => has_bytes = true,
                    _ => {}
                }
            }
            if has_str || has_bytes {
                if has_int {
                    for r in 0..self.count {
                        let idx = r * self.nfields + c;
                        if self.cell_kinds[idx] == CELL_INT {
                            let s = rt::new_string(&(self.cells[idx] as i64).to_string()) as c_long;
                            self.cells[idx] = s;
                            if s != 0 {
                                self.owned.push(s);
                            }
                        }
                    }
                }
                col_types.push(if has_bytes && !has_str && !has_int {
                    rt::SOA_COL_BYTES
                } else {
                    rt::SOA_COL_STR
                });
            } else if has_int {
                let ct = if self.declared_types[c] == rt::SOA_COL_F64 {
                    rt::SOA_COL_F64
                } else {
                    rt::SOA_COL_INT
                };
                col_types.push(ct);
            } else {
                col_types.push(self.declared_types[c]);
            }
        }
        let Some(mut soa) = rt::SoaBuilder::new(&col_types, self.count) else {
            return 0;
        };
        for r in 0..self.count {
            for c in 0..self.nfields {
                soa.set(c, r, self.cells[r * self.nfields + c]);
            }
        }
        let inst = soa.finish();
        self.owned.clear();
        inst as i64
    }
}

impl Drop for RowsBuilder {
    fn drop(&mut self) {
        for &v in &self.owned {
            rt::drop_value(v as i64);
        }
    }
}

pub trait DbConn: Send + Sync + Any {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError>;
    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError>;
    fn as_any(&self) -> &dyn Any;
}

pub trait DbDriver: Send + Sync {
    fn name(&self) -> &'static str;
    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError>;
}

static RUST_DRIVERS: Mutex<[Option<&'static dyn DbDriver>; 16]> = Mutex::new([None; 16]);

pub fn register_rust_driver(driver: &'static dyn DbDriver) {
    let mut reg = RUST_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    for slot in reg.iter_mut() {
        if let Some(existing) = slot {
            if existing.name() == driver.name() {
                *slot = Some(driver);
                return;
            }
        }
    }
    for slot in reg.iter_mut() {
        if slot.is_none() {
            *slot = Some(driver);
            return;
        }
    }
    eprintln!("llmlang db: driver table full");
    std::process::abort();
}

fn find_rust_driver(name: &str) -> Option<&'static dyn DbDriver> {
    let reg = RUST_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    reg.iter().flatten().find(|d| d.name() == name).copied()
}

pub fn count_csv_fields(fields_csv: &str) -> usize {
    if fields_csv.is_empty() {
        return 0;
    }
    fields_csv.as_bytes().iter().filter(|&&b| b == b',').count() + 1
}

pub fn parse_csv_col_types(fields_csv: &str) -> Vec<u8> {
    if fields_csv.is_empty() {
        return Vec::new();
    }
    fields_csv
        .split(',')
        .map(|part| match part.rsplit_once(':') {
            Some((_, "f64")) => rt::SOA_COL_F64,
            Some((_, "str")) | Some((_, "json")) => rt::SOA_COL_STR,
            Some((_, "bytes")) => rt::SOA_COL_BYTES,
            _ => rt::SOA_COL_INT,
        })
        .collect()
}

#[repr(C)]
struct LlmDbConn {
    ty: c_int, // 4 = RT_TYPE_DB
    driver: *mut DatabaseDriver,
    conn: c_long,
    last_error: Mutex<String>,
    rust_conn: Option<Arc<dyn DbConn>>,
}

impl LlmDbConn {
    #[inline]
    fn driver(&self) -> Option<&DatabaseDriver> {
        // SAFETY: registered `DatabaseDriver` descriptors live for `'static`.
        unsafe { self.driver.as_ref() }
    }

    fn set_last_error(&self, msg: &str) {
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
        g.push_str(msg);
    }

    fn last_error_string(&self) -> String {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn with_db_conn<R>(conn_ptr: i64, f: impl FnOnce(&LlmDbConn) -> R) -> Option<R> {
    let (ty, owned) = rt::probe_and_dup(conn_ptr)?;
    let _guard = if owned { Some(rt::RtVal::from_raw(conn_ptr)) } else { None };
    if ty != rt::RT_TYPE_DB {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_DB` allocation pinned by `_guard`.
    let conn = unsafe { &*(conn_ptr as *const LlmDbConn) };
    if conn.ty != 4 { None } else { Some(f(conn)) }
}

pub fn wrap_rust_conn(conn: Arc<dyn DbConn>) -> i64 {
    let ptr = rt::rt_alloc(size_of::<LlmDbConn>(), rt::RT_TYPE_DB) as *mut LlmDbConn;
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `ptr` is freshly allocated storage of `size_of::<LlmDbConn>()` bytes.
    unsafe {
        std::ptr::write(
            ptr,
            LlmDbConn {
                ty: 4,
                driver: std::ptr::null_mut(),
                conn: 0,
                last_error: Mutex::new(String::new()),
                rust_conn: Some(conn),
            },
        );
    }
    ptr as i64
}

pub fn with_rust_conn<T: DbConn + 'static, R>(conn_ptr: i64, f: impl FnOnce(&T) -> R) -> Option<R> {
    let arc = with_db_conn(conn_ptr, |c| c.rust_conn.clone()).flatten()?;
    let concrete = arc.as_any().downcast_ref::<T>()?;
    Some(f(concrete))
}

static G_DRIVERS: AtomicPtr<DatabaseDriver> = AtomicPtr::new(std::ptr::null_mut());

#[no_mangle]
pub extern "C" fn llm_db_null() -> c_long {
    G_NULL.text.as_ptr() as c_long
}

#[no_mangle]
pub extern "C" fn llm_db_is_null(v: c_long) -> c_int {
    c_int::from(v == G_NULL.text.as_ptr() as c_long)
}

#[no_mangle]
pub extern "C" fn db_null() -> i64 {
    llm_db_null() as i64
}

#[no_mangle]
pub extern "C" fn db_is_null(v: i64) -> i64 {
    llm_db_is_null(v as c_long) as i64
}

#[no_mangle]
pub extern "C" fn llm_db_wrap(driver: *mut DatabaseDriver, raw_conn: c_long) -> c_long {
    let conn = rt::rt_alloc(size_of::<LlmDbConn>(), rt::RT_TYPE_DB) as *mut LlmDbConn;
    if conn.is_null() {
        return 0;
    }
    // SAFETY: `conn` is freshly allocated storage of `size_of::<LlmDbConn>()` bytes.
    unsafe {
        std::ptr::write(
            conn,
            LlmDbConn {
                ty: 4,
                driver,
                conn: raw_conn,
                last_error: Mutex::new(String::new()),
                rust_conn: None,
            },
        );
    }
    conn as c_long
}

#[no_mangle]
pub extern "C" fn db_param(params_soa: c_long, i: c_int) -> c_long {
    if i < 0 {
        return 0;
    }
    // SAFETY: `params_soa` is a compiler-emitted SoA layout `[count, col_0..]` with `count > 0`.
    unsafe {
        let Some(soa) = rt::SoaView::from_raw(params_soa as i64) else {
            return 0;
        };
        if soa.is_empty() { 0 } else { soa.cell(i as usize, 0) }
    }
}

// ------------------------------------------------------------ DbRows builder

#[no_mangle]
pub extern "C" fn db_rows_init(r: *mut DbRows, nfields: c_int) {
    if r.is_null() {
        return;
    }
    let cols = if nfields > 0 { nfields as usize } else { 1 };
    let cap: usize = 16;
    let bytes = cap.checked_mul(cols).and_then(|n| n.checked_mul(size_of::<c_long>()));
    // SAFETY: `r` points to valid caller-owned `DbRows` storage.
    unsafe {
        let mut cells = match bytes {
            Some(n) => libc::malloc(n) as *mut c_long,
            None => std::ptr::null_mut(),
        };
        let mut col_types = if !cells.is_null() {
            libc::calloc(cols, 1) as *mut u8
        } else {
            std::ptr::null_mut()
        };
        if col_types.is_null() && !cells.is_null() {
            libc::free(cells as *mut c_void);
            cells = std::ptr::null_mut();
            col_types = std::ptr::null_mut();
        }
        (*r).nfields = nfields;
        (*r).count = 0;
        (*r).cap = if cells.is_null() { 0 } else { cap as c_long };
        (*r).cells = cells;
        (*r).owned_vals = std::ptr::null_mut();
        (*r).n_owned = 0;
        (*r).cap_owned = 0;
        (*r).col_types = col_types;
    }
}

#[no_mangle]
pub extern "C" fn db_rows_add(r: *mut DbRows, row: *const c_long, owned: *const u8) {
    if r.is_null() || row.is_null() {
        return;
    }
    // SAFETY: `r` was initialized by `db_rows_init`; `row` (and non-null `owned`) have `nfields` entries.
    unsafe {
        let r = &mut *r;
        let nf = r.nfields.max(0) as usize;
        let drop_row_owned = || {
            if !owned.is_null() {
                for c in 0..nf {
                    if *owned.add(c) != 0 {
                        rt::drop_value(*row.add(c) as i64);
                    }
                }
            }
        };

        let stride = nf.max(1);
        let cur_count = r.count.max(0) as usize;
        let cur_cap = r.cap.max(0) as usize;
        if r.cells.is_null() || cur_count >= cur_cap {
            let new_cap = if cur_cap > 0 {
                cur_cap.checked_mul(2)
            } else {
                Some(16)
            };
            let new_bytes = new_cap
                .and_then(|c| c.checked_mul(stride))
                .and_then(|n| n.checked_mul(size_of::<c_long>()));
            let Some((new_cap, new_bytes)) = new_cap.zip(new_bytes) else {
                drop_row_owned();
                return;
            };
            let p = libc::realloc(r.cells as *mut c_void, new_bytes) as *mut c_long;
            if p.is_null() {
                drop_row_owned();
                return;
            }
            r.cells = p;
            r.cap = new_cap as c_long;
        }

        if !owned.is_null() {
            let mut add_owned = 0usize;
            for c in 0..nf {
                if *owned.add(c) != 0 {
                    add_owned += 1;
                }
            }
            if add_owned > 0 {
                let cur_owned = r.n_owned.max(0) as usize;
                let Some(need) = cur_owned.checked_add(add_owned) else {
                    drop_row_owned();
                    return;
                };
                let mut new_cap = r.cap_owned.max(0) as usize;
                if need > new_cap || r.owned_vals.is_null() {
                    if new_cap == 0 {
                        new_cap = 64;
                    }
                    while new_cap < need {
                        let Some(next) = new_cap.checked_mul(2) else {
                            drop_row_owned();
                            return;
                        };
                        new_cap = next;
                    }
                    let Some(new_bytes) = new_cap.checked_mul(size_of::<c_long>()) else {
                        drop_row_owned();
                        return;
                    };
                    let p = libc::realloc(r.owned_vals as *mut c_void, new_bytes) as *mut c_long;
                    if p.is_null() {
                        drop_row_owned();
                        return;
                    }
                    r.owned_vals = p;
                    r.cap_owned = new_cap as c_long;
                }
                for c in 0..nf {
                    if *owned.add(c) != 0 {
                        let v = *row.add(c);
                        *r.owned_vals.add(r.n_owned as usize) = v;
                        r.n_owned += 1;
                        if !r.col_types.is_null() && llm_db_is_null(v) == 0 {
                            if rt::is_type(v as i64, rt::RT_TYPE_BYTES) {
                                *r.col_types.add(c) = rt::SOA_COL_BYTES;
                            } else if *r.col_types.add(c) == rt::SOA_COL_INT {
                                *r.col_types.add(c) = rt::SOA_COL_STR;
                            }
                        }
                    }
                }
            }
        }

        if nf > 0 {
            std::ptr::copy_nonoverlapping(row, r.cells.add(cur_count * nf), nf);
        }
        r.count += 1;
    }
}

#[no_mangle]
pub extern "C" fn db_rows_finish(r: *mut DbRows) -> c_long {
    if r.is_null() {
        return 0;
    }
    // SAFETY: `r` was initialized by `db_rows_init`; builds a refcounted SoA instance and frees staging buffers.
    unsafe {
        let r = &mut *r;
        let nf = r.nfields.max(0) as usize;
        let count = if r.cells.is_null() && nf > 0 { 0 } else { r.count.max(0) as usize };
        let col_types = if !r.col_types.is_null() && nf > 0 {
            std::slice::from_raw_parts(r.col_types, nf)
        } else {
            &[]
        };
        let Some(mut soa) = rt::SoaBuilder::new(col_types, count) else {
            db_rows_abort(r);
            return 0;
        };
        for c in 0..nf {
            for i in 0..count {
                soa.set(c, i, *r.cells.add(i * nf + c));
            }
        }
        libc::free(r.cells as *mut c_void);
        r.cells = std::ptr::null_mut();
        r.count = 0;
        r.cap = 0;
        libc::free(r.owned_vals as *mut c_void);
        r.owned_vals = std::ptr::null_mut();
        r.n_owned = 0;
        r.cap_owned = 0;
        libc::free(r.col_types as *mut c_void);
        r.col_types = std::ptr::null_mut();
        soa.finish() as c_long
    }
}

#[no_mangle]
pub extern "C" fn db_rows_abort(r: *mut DbRows) {
    if r.is_null() {
        return;
    }
    // SAFETY: `r` was initialized by `db_rows_init`; drops owned cells and frees staging buffers.
    unsafe {
        let r = &mut *r;
        if !r.owned_vals.is_null() {
            for i in 0..(r.n_owned.max(0) as usize) {
                rt::drop_value(*r.owned_vals.add(i) as i64);
            }
            libc::free(r.owned_vals as *mut c_void);
        }
        r.owned_vals = std::ptr::null_mut();
        r.n_owned = 0;
        r.cap_owned = 0;
        libc::free(r.cells as *mut c_void);
        r.cells = std::ptr::null_mut();
        r.count = 0;
        r.cap = 0;
        libc::free(r.col_types as *mut c_void);
        r.col_types = std::ptr::null_mut();
    }
}

// ------------------------------------------------------------ driver registry

#[no_mangle]
pub extern "C" fn db_register_driver(driver: *mut DatabaseDriver) {
    if driver.is_null() {
        return;
    }
    let mut head = G_DRIVERS.load(Ordering::Acquire);
    loop {
        // SAFETY: `driver` is a static driver descriptor not yet published in `G_DRIVERS`.
        unsafe { (*driver).next = head };
        match G_DRIVERS.compare_exchange_weak(head, driver, Ordering::Release, Ordering::Acquire) {
            Ok(_) => break,
            Err(h) => head = h,
        }
    }
}

#[no_mangle]
pub extern "C" fn db_find_driver(name: *const c_char) -> *mut DatabaseDriver {
    // SAFETY: `name` is null or a valid NUL-terminated C string.
    let Some(want) = (unsafe { rt::cstr_bytes(name) }) else {
        return std::ptr::null_mut();
    };
    let mut curr = G_DRIVERS.load(Ordering::Acquire);
    while !curr.is_null() {
        // SAFETY: `G_DRIVERS` entries are `'static` descriptors published with Release ordering.
        let (have, next) = unsafe {
            let d = &*curr;
            (rt::cstr_bytes(d.name), d.next)
        };
        if have == Some(want) {
            return curr;
        }
        curr = next;
    }
    std::ptr::null_mut()
}

fn record_c_error(conn: &LlmDbConn) {
    let Some(drv) = conn.driver() else {
        rt::set_error(500, "database error");
        return;
    };
    let err = drv
        .get_error
        .map(|f| f(conn.conn))
        .unwrap_or(std::ptr::null());
    let code = drv.error_code.map(|f| f(conn.conn)).unwrap_or(500);
    // SAFETY: `get_error` returns null or a valid NUL-terminated C string owned by the driver.
    let err_str = unsafe { rt::cstr_lossy(err) };
    conn.set_last_error(&err_str);
    let msg = if err_str.is_empty() { "database error" } else { &err_str };
    rt::set_error(code, msg);
}

#[no_mangle]
pub extern "C" fn llm_drop_db(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let ptr = s as *mut LlmDbConn;
        // SAFETY: called only by `llm_drop` when the `RT_TYPE_DB` refcount reaches zero.
        unsafe {
            if let Some(drv) = (*ptr).driver() {
                if let Some(close_fn) = drv.close {
                    close_fn((*ptr).conn);
                }
            }
            std::ptr::drop_in_place(ptr);
        }
    });
}

// ------------------------------------------------------------ FFI entry points

fn connect_str(driver_name: &str, conn_str: &str) -> i64 {
    if let Some(drv) = find_rust_driver(driver_name) {
        return match drv.connect(conn_str) {
            Ok(conn) => {
                rt::clear_error();
                wrap_rust_conn(conn)
            }
            Err(e) => {
                let code = if e.code != 0 { e.code } else { 503 };
                let msg = if e.msg.is_empty() {
                    format!("db: {} connection failed", driver_name)
                } else {
                    e.msg
                };
                rt::set_error(code, &msg);
                0
            }
        };
    }

    let Ok(c_drv) = CString::new(driver_name) else {
        return 0;
    };
    let Ok(c_conn) = CString::new(conn_str) else {
        return 0;
    };
    let drv = db_find_driver(c_drv.as_ptr());
    if drv.is_null() {
        rt::set_error(
            501,
            &format!(
                "db: no driver '{}' (link it: I sqlite enabled, I pg enabled or I duckdb enabled)",
                driver_name
            ),
        );
        return 0;
    }
    // SAFETY: `drv` was returned by `db_find_driver` from the `'static` registry.
    let Some(connect_fn) = (unsafe { (*drv).connect }) else {
        rt::set_error(501, "db: driver cannot connect directly");
        return 0;
    };
    let raw_conn = connect_fn(c_conn.as_ptr());
    if raw_conn == 0 {
        if rt::error_code() == 0 {
            rt::set_error(503, &format!("db: {} connection failed", driver_name));
        }
        return 0;
    }
    llm_db_wrap(drv, raw_conn) as i64
}

#[no_mangle]
pub extern "C" fn llm_db_connect(driver_name_ptr: i64, conn_str_ptr: i64) -> i64 {
    rt::guard("llm_db_connect", 0, || {
        let Some(drv) = rt::arg_cstr_string(driver_name_ptr) else {
            return 0;
        };
        let Some(conn) = rt::arg_cstr_string(conn_str_ptr) else {
            return 0;
        };
        connect_str(&drv, &conn)
    })
}

#[no_mangle]
pub extern "C" fn llm_db_query(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    params_soa: i64,
) -> i64 {
    rt::guard("llm_db_query", 0, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        let Some(fields_csv) = rt::arg_cstr_string(fields_csv_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let params = DbParams::from_soa(params_soa);
                return match rc.query(&sql, &fields_csv, &params) {
                    Ok(soa) => {
                        rt::clear_error();
                        soa
                    }
                    Err(e) => {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "database error" } else { &e.msg };
                        rt::set_error(code, msg);
                        0
                    }
                };
            }
            let Some(query_fn) = conn.driver().and_then(|d| d.query) else {
                return 0;
            };
            let res = query_fn(
                conn.conn,
                sql_ptr as *const c_char,
                fields_csv_ptr as *const c_char,
                params_soa as c_long,
            );
            if res == 0 {
                record_c_error(conn);
            } else {
                rt::clear_error();
            }
            res as i64
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn llm_db_exec(conn_ptr: i64, sql_ptr: i64, params_soa: i64) -> i64 {
    rt::guard("llm_db_exec", -1, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db exec: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let params = DbParams::from_soa(params_soa);
                return match rc.exec(&sql, &params) {
                    Ok(n) => {
                        rt::clear_error();
                        n
                    }
                    Err(e) => {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "database error" } else { &e.msg };
                        rt::set_error(code, msg);
                        -1
                    }
                };
            }
            let Some(exec_fn) = conn.driver().and_then(|d| d.exec) else {
                return -1;
            };
            let res = exec_fn(conn.conn, sql_ptr as *const c_char, params_soa as c_long);
            if res < 0 {
                record_c_error(conn);
            } else {
                rt::clear_error();
            }
            res as i64
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db exec: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn llm_db_error(conn_ptr: i64) -> i64 {
    rt::guard("llm_db_error", 0, || {
        with_db_conn(conn_ptr, |conn| rt::new_string(&conn.last_error_string()))
            .unwrap_or_else(rt::empty_string)
    })
}

// ------------------------------------------------------------ service bindings

fn userinfo_encode(inp: &str) -> String {
    let mut out = String::with_capacity(inp.len());
    for &b in inp.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn read_binding_file(dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(key)).ok()?;
    let first = text.lines().next().unwrap_or("");
    let trimmed = first.trim_end_matches(|c| matches!(c, '\n' | '\r' | ' ' | '\t'));
    Some(trimmed.to_string())
}

fn build_binding_conn_str(root: &str, driver_name: &str, binding_name: &str) -> String {
    let dir = Path::new(root).join(binding_name);
    if let Some(url) = read_binding_file(&dir, "url")
        .or_else(|| read_binding_file(&dir, "connection-string"))
    {
        return url;
    }
    if driver_name == "sqlite" {
        if let Some(p) = read_binding_file(&dir, "database")
            .or_else(|| read_binding_file(&dir, "path"))
        {
            return format!("sqlite://{}", p);
        }
        return String::new();
    }
    let Some(host) = read_binding_file(&dir, "host") else {
        return String::new();
    };
    let port = read_binding_file(&dir, "port");
    let username = read_binding_file(&dir, "username")
        .or_else(|| read_binding_file(&dir, "user"))
        .map(|u| userinfo_encode(&u));
    let password = read_binding_file(&dir, "password").map(|p| userinfo_encode(&p));
    let database = read_binding_file(&dir, "database");

    let mut url = format!("{}://", driver_name);
    if let Some(u) = username {
        url.push_str(&u);
        if let Some(p) = password {
            url.push(':');
            url.push_str(&p);
        }
        url.push('@');
    }
    url.push_str(&host);
    if let Some(port) = port {
        url.push(':');
        url.push_str(&port);
    }
    if let Some(db) = database {
        url.push('/');
        url.push_str(&db);
    }
    url
}

#[no_mangle]
pub extern "C" fn llm_db_connect_binding(driver_name_ptr: i64, binding_name_ptr: i64) -> i64 {
    rt::guard("llm_db_connect_binding", 0, || {
        let Some(driver_name) = rt::arg_cstr_string(driver_name_ptr) else {
            return 0;
        };
        let Some(binding_name) = rt::arg_cstr_string(binding_name_ptr) else {
            return 0;
        };
        let root = std::env::var("SERVICE_BINDING_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bindings".to_string());
        let conn_str = build_binding_conn_str(&root, &driver_name, &binding_name);
        connect_str(&driver_name, &conn_str)
    })
}

// ------------------------------------------------------------ compiler wrappers

#[no_mangle]
pub extern "C" fn db_connect(driver_name_ptr: i64, conn_str_ptr: i64) -> i64 {
    llm_db_connect(driver_name_ptr, conn_str_ptr)
}

#[no_mangle]
pub extern "C" fn db_connect_binding(driver_name_ptr: i64, binding_name_ptr: i64) -> i64 {
    llm_db_connect_binding(driver_name_ptr, binding_name_ptr)
}

#[no_mangle]
pub extern "C" fn db_query(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    params_soa: i64,
) -> i64 {
    llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, params_soa)
}

#[no_mangle]
pub extern "C" fn db_exec(conn_ptr: i64, sql_ptr: i64, params_soa: i64) -> i64 {
    llm_db_exec(conn_ptr, sql_ptr, params_soa)
}

#[no_mangle]
pub extern "C" fn db_error(conn_ptr: i64) -> i64 {
    llm_db_error(conn_ptr)
}

#[no_mangle]
pub extern "C" fn db_insert(conn_ptr: i64, sql_ptr: i64, rows_soa: i64) -> i64 {
    rt::guard("db_insert", -1, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db insert: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            // SAFETY: `rows_soa` is a compiler-emitted SoA instance (or integer/null).
            let Some(soa) = (unsafe { rt::SoaView::from_raw(rows_soa) }) else {
                rt::set_error(400, "db insert: no rows");
                return -1;
            };
            let nfields = sql.as_bytes().iter().filter(|&&b| b == b'?').count();
            let count = soa.len();
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let mut done: i64 = 0;
                for r in 0..count {
                    let row_params = DbParams::from_soa_row(soa, r);
                    if let Err(e) = rc.exec(&sql, &row_params) {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "failed" } else { &e.msg };
                        rt::set_error(code, &format!("db insert: row {}: {}", r, msg));
                        return -1;
                    }
                    done += 1;
                }
                rt::clear_error();
                return done;
            }
            let Some(exec_fn) = conn.driver().and_then(|d| d.exec) else {
                return -1;
            };
            let col_types: Vec<u8> = (0..nfields).map(|c| soa.col_type(c)).collect();
            let mut done: i64 = 0;
            for r in 0..count {
                let Some(mut row_soa) = rt::SoaBuilder::new(&col_types, 1) else {
                    rt::set_error(500, "db insert: out of memory");
                    return -1;
                };
                for c in 0..nfields {
                    // SAFETY: `c < nfields` and `r < count`.
                    let mut v = unsafe { soa.cell(c, r) };
                    if (col_types[c] == rt::SOA_COL_STR || col_types[c] == rt::SOA_COL_BYTES)
                        && v != 0
                    {
                        v = rt::dup_value(v as i64) as c_long;
                    }
                    row_soa.set(c, 0, v);
                }
                let n = exec_fn(
                    conn.conn,
                    sql_ptr as *const c_char,
                    row_soa.as_raw() as c_long,
                );
                drop(row_soa);
                if n < 0 {
                    record_c_error(conn);
                    let code = match rt::error_code() {
                        0 => 500,
                        c => c,
                    };
                    let err_str = conn.last_error_string();
                    let msg = if err_str.is_empty() { "failed" } else { &err_str };
                    rt::set_error(code, &format!("db insert: row {}: {}", r, msg));
                    return -1;
                }
                done += 1;
            }
            rt::clear_error();
            done
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db insert: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn db_get(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    key_soa: i64,
) -> i64 {
    llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, key_soa)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_percent_encoding() {
        assert_eq!(userinfo_encode("alice_1-2.3~"), "alice_1-2.3~");
        assert_eq!(
            userinfo_encode("s3cret/with@odd:chars"),
            "s3cret%2Fwith%40odd%3Achars"
        );
    }

    #[test]
    fn binding_url_construction() {
        let base = std::env::temp_dir().join(format!("llm-db-bind-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("pg1")).unwrap();
        fs::write(base.join("pg1/host"), "db.internal\n").unwrap();
        fs::write(base.join("pg1/port"), "5432\n").unwrap();
        fs::write(base.join("pg1/username"), "app").unwrap();
        fs::write(base.join("pg1/password"), "p@ss:word/1").unwrap();
        fs::write(base.join("pg1/database"), "ledger\n").unwrap();

        fs::create_dir_all(base.join("sq1")).unwrap();
        fs::write(base.join("sq1/path"), "/tmp/a.db\n").unwrap();

        fs::create_dir_all(base.join("direct")).unwrap();
        fs::write(base.join("direct/url"), "postgresql://direct/db  \n").unwrap();

        let root = base.to_str().unwrap();
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "pg1"),
            "postgresql://app:p%40ss%3Aword%2F1@db.internal:5432/ledger"
        );
        assert_eq!(
            build_binding_conn_str(root, "sqlite", "sq1"),
            "sqlite:///tmp/a.db"
        );
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "direct"),
            "postgresql://direct/db"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn null_sentinel_layout() {
        let ptr = llm_db_null();
        assert_eq!(llm_db_is_null(ptr), 1);
        assert_eq!(llm_db_is_null(0), 0);
        assert_eq!(size_of::<LlmRtHeader>(), 12);
        let hdr = (ptr as usize - 12) as *const LlmRtHeader;
        unsafe {
            assert_eq!((*hdr).magic, LLM_RT_MAGIC);
            assert_eq!((*hdr).ty, rt::RT_TYPE_STRING);
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), LLM_RT_IMMORTAL);
        }
    }
}
