use llm_rt_sys as rt;
use llm_rt_sys::raw::DbRows;
use std::ffi::{c_int, c_long, c_void};
use std::mem::size_of;

use crate::llm_db_is_null;

const CELL_NULL: u8 = 0;
const CELL_INT: u8 = 1;
const CELL_STR: u8 = 2;
const CELL_BYTES: u8 = 3;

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
        self.cells.push(crate::llm_db_null());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_field_parsing_and_counting() {
        assert_eq!(count_csv_fields(""), 0);
        assert_eq!(count_csv_fields("id:int"), 1);
        assert_eq!(count_csv_fields("id:int,name:str,raw:bytes,score:f64,payload:json"), 5);
        assert_eq!(parse_csv_col_types(""), Vec::<u8>::new());
        assert_eq!(
            parse_csv_col_types("id:int,name:str,raw:bytes,score:f64,payload:json,plain"),
            vec![
                rt::SOA_COL_INT,
                rt::SOA_COL_STR,
                rt::SOA_COL_BYTES,
                rt::SOA_COL_F64,
                rt::SOA_COL_STR,
                rt::SOA_COL_INT,
            ]
        );
    }

    #[test]
    fn rows_builder_empty_and_type_promotion() {
        let b = RowsBuilder::new_typed("id:int,score:f64");
        assert_eq!(b.nfields(), 2);
        let soa_raw = b.finish();
        assert_ne!(soa_raw, 0);
        // SAFETY: `soa_raw` was just built by `RowsBuilder::finish`.
        let view = unsafe { rt::SoaView::from_raw(soa_raw) }.expect("valid soa");
        assert_eq!(view.len(), 0);
        assert_eq!(view.col_type(1), rt::SOA_COL_F64);
        rt::drop_value(soa_raw);
    }
}
