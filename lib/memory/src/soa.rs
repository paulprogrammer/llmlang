use crate::{drop_val, LlmRtHeader, LLM_RT_MAGIC, RT_TYPE_SOA};
use std::ffi::{c_long, c_void};
use std::mem::size_of;
use std::sync::atomic::AtomicU32;

pub const LLM_SOA_PREFIX: usize = 32;

pub const SOA_COL_INT: u8 = 0;
pub const SOA_COL_F64: u8 = 1;
pub const SOA_COL_STR: u8 = 2;
pub const SOA_COL_BYTES: u8 = 3;

#[repr(C)]
pub struct LlmSoaPrefix {
    pub ptr_mask: u64,
    pub field_count: u32,
    pub flags: u32,
    pub _pad: u32,
    pub header: LlmRtHeader,
}

const _: () = {
    assert!(size_of::<LlmSoaPrefix>() == LLM_SOA_PREFIX);
    assert!(LLM_SOA_PREFIX - std::mem::offset_of!(LlmSoaPrefix, header) == size_of::<LlmRtHeader>());
};

// SAFETY: caller guarantees `col_types` is null or readable for `nfields` bytes.
unsafe fn alloc_soa_inner(count: c_long, nfields: usize, col_types: *const u8) -> *mut c_long {
    let nrows = count.max(0) as usize;
    let Some(desc_bytes) = nfields
        .checked_add(1)
        .and_then(|n| n.checked_mul(size_of::<c_long>()))
    else {
        return std::ptr::null_mut();
    };
    let Some(total) = LLM_SOA_PREFIX
        .checked_add(desc_bytes)
        .and_then(|n| n.checked_add(nfields))
    else {
        return std::ptr::null_mut();
    };
    let base = libc::malloc(total) as *mut u8;
    if base.is_null() {
        return std::ptr::null_mut();
    }

    let mut ptr_mask: u64 = 0;
    if !col_types.is_null() {
        for c in 0..nfields.min(64) {
            let ct = *col_types.add(c);
            if ct == SOA_COL_STR || ct == SOA_COL_BYTES {
                ptr_mask |= 1u64 << c;
            }
        }
    }

    let prefix = base as *mut LlmSoaPrefix;
    std::ptr::write(
        prefix,
        LlmSoaPrefix {
            ptr_mask,
            field_count: nfields as u32,
            flags: 0,
            _pad: 0,
            header: LlmRtHeader {
                magic: LLM_RT_MAGIC,
                ty: RT_TYPE_SOA,
                ref_cnt: AtomicU32::new(1),
            },
        },
    );

    let payload = base.add(LLM_SOA_PREFIX) as *mut c_long;
    *payload = nrows as c_long;
    let col_types_dst = (payload as *mut u8).add(desc_bytes);
    if !col_types.is_null() {
        if nfields > 0 {
            std::ptr::copy_nonoverlapping(col_types, col_types_dst, nfields);
        }
    } else if nfields > 0 {
        std::ptr::write_bytes(col_types_dst, SOA_COL_INT, nfields);
    }

    let alloc_rows = nrows.max(1);
    let Some(col_bytes) = alloc_rows.checked_mul(size_of::<c_long>()) else {
        libc::free(base as *mut c_void);
        return std::ptr::null_mut();
    };
    for c in 0..nfields {
        let mut col: *mut c_void = std::ptr::null_mut();
        if libc::posix_memalign(&mut col, 64, col_bytes) != 0 || col.is_null() {
            for prev in 0..c {
                libc::free(*payload.add(1 + prev) as *mut c_void);
            }
            libc::free(base as *mut c_void);
            return std::ptr::null_mut();
        }
        std::ptr::write_bytes(col as *mut u8, 0, col_bytes);
        *payload.add(1 + c) = col as c_long;
    }

    payload
}

pub fn soa_alloc(count: usize, col_types: &[u8]) -> *mut c_long {
    // SAFETY: `col_types` is valid for `col_types.len()` bytes.
    unsafe { alloc_soa_inner(count as c_long, col_types.len(), col_types.as_ptr()) }
}

#[no_mangle]
pub extern "C" fn llm_soa_alloc(
    count: c_long,
    field_count: c_long,
    col_types: *const u8,
) -> *mut c_long {
    if count < 0 || field_count < 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: caller guarantees `col_types` is null or readable for `field_count` bytes.
    let ptr = unsafe { alloc_soa_inner(count, field_count as usize, col_types) };
    if ptr.is_null() {
        eprintln!("llmlang: out of memory allocating a shape instance");
        std::process::abort();
    }
    ptr
}

// SAFETY: `addr` must be a live `RT_TYPE_SOA` payload whose refcount reached 0.
pub(crate) unsafe fn drop_soa_payload(addr: usize) {
    let prefix = (addr - LLM_SOA_PREFIX) as *const LlmSoaPrefix;
    let nfields = (*prefix).field_count as usize;
    let base = addr as *const c_long;
    let count = (*base).max(0) as usize;
    let col_types = (addr + (1 + nfields) * size_of::<c_long>()) as *const u8;
    for c in 0..nfields {
        let col_ptr = *base.add(1 + c) as *mut c_long;
        if !col_ptr.is_null() {
            let ct = *col_types.add(c);
            if ct == SOA_COL_STR || ct == SOA_COL_BYTES {
                for r in 0..count {
                    let cell = *col_ptr.add(r);
                    if cell != 0 {
                        drop_val(cell);
                    }
                }
            }
            libc::free(col_ptr as *mut c_void);
        }
    }
    libc::free(prefix as *mut c_void);
}
