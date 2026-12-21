use crate::{drop_value, soa_alloc, LlmSoaPrefix, LLM_SOA_PREFIX, RT_TYPE_SOA, SOA_COL_INT};
use std::ffi::c_long;

/// Borrowed view over a Struct-of-Arrays instance (`[count, col_0, col_1, ...]`).
#[derive(Clone, Copy)]
pub struct SoaView {
    base: *const c_long,
    count: usize,
    nfields: usize,
    col_types: *const u8,
}

impl SoaView {
    /// # Safety
    /// SAFETY: If non-zero, `inst` must point to a live `RT_TYPE_SOA` instance
    /// allocated by `llm_soa_alloc` for the duration of any column reads.
    #[inline]
    pub unsafe fn from_raw(inst: i64) -> Option<Self> {
        if inst == 0 || !llm_memory::rt_is_type(inst as c_long, RT_TYPE_SOA) {
            return None;
        }
        let base = inst as *const c_long;
        let prefix = (inst as usize - LLM_SOA_PREFIX) as *const LlmSoaPrefix;
        let nfields = (*prefix).field_count as usize;
        let count = (*base).max(0) as usize;
        let col_types = (inst as usize + (1 + nfields) * std::mem::size_of::<c_long>()) as *const u8;
        Some(SoaView {
            base,
            count,
            nfields,
            col_types,
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn nfields(&self) -> usize {
        self.nfields
    }

    #[inline]
    pub fn col_type(&self, col: usize) -> u8 {
        if col >= self.nfields {
            return SOA_COL_INT;
        }
        // SAFETY: `self.col_types` has `self.nfields` trailing bytes.
        unsafe { *self.col_types.add(col) }
    }

    /// # Safety
    /// SAFETY: `col` must be within the SoA instance's field count and the backing allocation must stay live.
    #[inline]
    pub unsafe fn col(&self, col: usize) -> &[c_long] {
        if self.count == 0 || col >= self.nfields {
            return &[];
        }
        let p = *self.base.add(col + 1) as *const c_long;
        if p.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(p, self.count)
        }
    }

    /// # Safety
    /// SAFETY: `col` must be within the SoA instance's field count and `row < self.len()`.
    #[inline]
    pub unsafe fn cell(&self, col: usize, row: usize) -> c_long {
        if col >= self.nfields || row >= self.count {
            return 0;
        }
        let p = *self.base.add(col + 1) as *const c_long;
        if p.is_null() {
            0
        } else {
            *p.add(row)
        }
    }
}

/// RAII builder for a refcounted `RT_TYPE_SOA` instance.
/// Automatically drops populated cells and frees all columns and prefix via
/// `llm_drop` on drop unless finalized via [`SoaBuilder::finish`].
pub struct SoaBuilder {
    instance: *mut c_long,
    nfields: usize,
    count: usize,
}

impl SoaBuilder {
    pub fn new(col_types: &[u8], count: usize) -> Option<Self> {
        let instance = soa_alloc(count, col_types);
        if instance.is_null() {
            return None;
        }
        Some(SoaBuilder {
            instance,
            nfields: col_types.len(),
            count,
        })
    }

    #[inline]
    pub fn set(&mut self, col: usize, row: usize, val: c_long) {
        assert!(col < self.nfields && row < self.count);
        // SAFETY: `self.instance` holds `1 + self.nfields` pointers and column `col` has `count` slots.
        unsafe {
            let col_ptr = *self.instance.add(col + 1) as *mut c_long;
            *col_ptr.add(row) = val;
        }
    }

    #[inline]
    pub fn as_raw(&self) -> *mut c_long {
        self.instance
    }

    pub fn finish(mut self) -> *mut c_long {
        let inst = self.instance;
        self.instance = std::ptr::null_mut();
        inst
    }
}

impl Drop for SoaBuilder {
    fn drop(&mut self) {
        if !self.instance.is_null() {
            drop_value(self.instance as i64);
        }
    }
}
