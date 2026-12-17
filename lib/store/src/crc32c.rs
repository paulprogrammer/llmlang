//! CRC32C (Castagnoli), the integrity checksum GCS reports.
//!
//! Software slicing-by-8 implementation: an integrity check, not a security
//! primitive, so it sits outside the FIPS boundary.

use std::ffi::{c_char, c_void};

const fn make_table() -> [[u32; 256]; 8] {
    let mut table = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if (c & 1) != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        table[0][i] = c;
        i += 1;
    }
    let mut i = 0usize;
    while i < 256 {
        let mut t = 1usize;
        while t < 8 {
            let prev = table[t - 1][i];
            table[t][i] = (prev >> 8) ^ table[0][(prev & 0xff) as usize];
            t += 1;
        }
        i += 1;
    }
    table
}

static TABLE: [[u32; 256]; 8] = make_table();

pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        crc = TABLE[7][(lo & 0xff) as usize]
            ^ TABLE[6][((lo >> 8) & 0xff) as usize]
            ^ TABLE[5][((lo >> 16) & 0xff) as usize]
            ^ TABLE[4][(lo >> 24) as usize]
            ^ TABLE[3][c[4] as usize]
            ^ TABLE[2][c[5] as usize]
            ^ TABLE[1][c[6] as usize]
            ^ TABLE[0][c[7] as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ TABLE[0][((crc as u8) ^ b) as usize];
    }
    !crc
}

pub fn crc32c_b64_bytes(crc: u32) -> [u8; 8] {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = crc.to_be_bytes();
    [
        TBL[(b[0] >> 2) as usize],
        TBL[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize],
        TBL[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize],
        TBL[(b[2] & 63) as usize],
        TBL[(b[3] >> 2) as usize],
        TBL[((b[3] & 3) << 4) as usize],
        b'=',
        b'=',
    ]
}

pub fn crc32c_b64_string(crc: u32) -> String {
    let bytes = crc32c_b64_bytes(crc);
    std::str::from_utf8(&bytes).unwrap().to_string()
}

#[no_mangle]
pub extern "C" fn llm_crc32c(crc: u32, data: *const c_void, len: usize) -> u32 {
    if len == 0 || data.is_null() {
        return crc;
    }
    let slice = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
    crc32c(crc, slice)
}

#[no_mangle]
pub extern "C" fn llm_crc32c_b64(crc: u32, out: *mut c_char) {
    if out.is_null() {
        return;
    }
    let b = crc32c_b64_bytes(crc);
    unsafe {
        std::ptr::copy_nonoverlapping(b.as_ptr(), out as *mut u8, 8);
        *(out.add(8)) = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3720_check_value() {
        let c = crc32c(0, b"123456789");
        assert_eq!(c, 0xE306_9283);
        assert_eq!(crc32c_b64_string(c), "4waSgw==");
    }

    #[test]
    fn incremental_and_empty() {
        assert_eq!(crc32c(0, b""), 0);
        let a = crc32c(0, b"1234");
        let b = crc32c(a, b"56789");
        assert_eq!(b, 0xE306_9283);

        // Exercise slicing-by-8 over > 64 bytes.
        let payload: Vec<u8> = (0..137u8).collect();
        let whole = crc32c(0, &payload);
        let mut step = 0u32;
        for &byte in &payload {
            step = crc32c(step, &[byte]);
        }
        assert_eq!(whole, step);
    }

    #[test]
    fn c_abi_b64_nul_terminated() {
        let mut out = [0x7fu8 as c_char; 9];
        llm_crc32c_b64(0xE306_9283, out.as_mut_ptr());
        let s = unsafe { std::ffi::CStr::from_ptr(out.as_ptr()) };
        assert_eq!(s.to_str().unwrap(), "4waSgw==");
    }
}
