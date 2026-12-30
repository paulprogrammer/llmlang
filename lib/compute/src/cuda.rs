//! Dynamic CUDA Driver API (`libcuda.so.1`) backend for PTX 7.0 kernels.
//! Only loads the canonical system soname with `RTLD_NOW | RTLD_LOCAL`; never
//! loads libraries from relative or current-directory paths.

use llm_rt_sys::raw::ComputeKernelDesc;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::Mutex;

#[cfg(target_os = "linux")]
const CUDA_SONAME: &[u8] = b"libcuda.so.1\0";

type CuResult = c_int;
type CuDevice = c_int;
type CuContext = *mut c_void;
type CuModule = *mut c_void;
type CuFunction = *mut c_void;
type CuDevicePtr = u64;

#[allow(non_snake_case)]
struct CudaApi {
    _lib: *mut c_void,
    cuInit: unsafe extern "C" fn(c_uint) -> CuResult,
    cuDeviceGetCount: unsafe extern "C" fn(*mut c_int) -> CuResult,
    cuDeviceGet: unsafe extern "C" fn(*mut CuDevice, c_int) -> CuResult,
    cuDeviceGetName: unsafe extern "C" fn(*mut c_char, c_int, CuDevice) -> CuResult,
    cuCtxCreate: unsafe extern "C" fn(*mut CuContext, c_uint, CuDevice) -> CuResult,
    cuCtxSetCurrent: unsafe extern "C" fn(CuContext) -> CuResult,
    cuModuleLoadData: unsafe extern "C" fn(*mut CuModule, *const c_void) -> CuResult,
    cuModuleGetFunction: unsafe extern "C" fn(*mut CuFunction, CuModule, *const c_char) -> CuResult,
    cuMemAlloc: unsafe extern "C" fn(*mut CuDevicePtr, usize) -> CuResult,
    cuMemFree: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
    cuMemcpyHtoD: unsafe extern "C" fn(CuDevicePtr, *const c_void, usize) -> CuResult,
    cuMemcpyDtoH: unsafe extern "C" fn(*mut c_void, CuDevicePtr, usize) -> CuResult,
    cuLaunchKernel: unsafe extern "C" fn(
        CuFunction,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        *mut c_void,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> CuResult,
    cuCtxSynchronize: unsafe extern "C" fn() -> CuResult,
}

unsafe impl Send for CudaApi {}
unsafe impl Sync for CudaApi {}

pub(crate) struct CudaBackend {
    api: CudaApi,
    ctx: CuContext,
    pub device_name: String,
    modules: Mutex<HashMap<u64, usize>>, // hash -> CUfunction as usize
}

unsafe impl Send for CudaBackend {}
unsafe impl Sync for CudaBackend {}

unsafe fn load_sym<T>(lib: *mut c_void, name: &[u8]) -> Result<T, String> {
    let p = libc::dlsym(lib, name.as_ptr() as *const c_char);
    if p.is_null() {
        let s = CStr::from_bytes_with_nul_unchecked(name).to_string_lossy();
        return Err(format!("CUDA missing symbol {}", s));
    }
    Ok(std::mem::transmute_copy(&p))
}

impl CudaBackend {
    pub(crate) fn try_init() -> Result<Self, String> {
        #[cfg(not(target_os = "linux"))]
        {
            return Err("CUDA unavailable on this OS".to_string());
        }
        #[cfg(target_os = "linux")]
        unsafe {
            let lib = libc::dlopen(
                CUDA_SONAME.as_ptr() as *const c_char,
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return Err("libcuda.so.1 not present".to_string());
            }
            let api = CudaApi {
                _lib: lib,
                cuInit: load_sym(lib, b"cuInit\0")?,
                cuDeviceGetCount: load_sym(lib, b"cuDeviceGetCount\0")?,
                cuDeviceGet: load_sym(lib, b"cuDeviceGet\0")?,
                cuDeviceGetName: load_sym(lib, b"cuDeviceGetName\0")?,
                cuCtxCreate: load_sym(lib, b"cuCtxCreate_v2\0")?,
                cuCtxSetCurrent: load_sym(lib, b"cuCtxSetCurrent\0")?,
                cuModuleLoadData: load_sym(lib, b"cuModuleLoadData\0")?,
                cuModuleGetFunction: load_sym(lib, b"cuModuleGetFunction\0")?,
                cuMemAlloc: load_sym(lib, b"cuMemAlloc_v2\0")?,
                cuMemFree: load_sym(lib, b"cuMemFree_v2\0")?,
                cuMemcpyHtoD: load_sym(lib, b"cuMemcpyHtoD_v2\0")?,
                cuMemcpyDtoH: load_sym(lib, b"cuMemcpyDtoH_v2\0")?,
                cuLaunchKernel: load_sym(lib, b"cuLaunchKernel\0")?,
                cuCtxSynchronize: load_sym(lib, b"cuCtxSynchronize\0")?,
            };
            let rc = (api.cuInit)(0);
            if rc != 0 {
                return Err(format!("cuInit failed ({})", rc));
            }
            let mut count: c_int = 0;
            if (api.cuDeviceGetCount)(&mut count) != 0 || count <= 0 {
                return Err("no CUDA devices found".to_string());
            }
            let mut dev: CuDevice = 0;
            if (api.cuDeviceGet)(&mut dev, 0) != 0 {
                return Err("cuDeviceGet failed".to_string());
            }
            let mut name_buf = [0 as c_char; 256];
            let _ = (api.cuDeviceGetName)(name_buf.as_mut_ptr(), 256, dev);
            let device_name = CStr::from_ptr(name_buf.as_ptr()).to_string_lossy().into_owned();
            let mut ctx: CuContext = std::ptr::null_mut();
            let crc = (api.cuCtxCreate)(&mut ctx, 0, dev);
            if crc != 0 || ctx.is_null() {
                return Err(format!("cuCtxCreate_v2 failed ({})", crc));
            }
            Ok(Self {
                api,
                ctx,
                device_name,
                modules: Mutex::new(HashMap::new()),
            })
        }
    }

    /// Returns `Ok(true)` if handled cleanly, `Ok(false)` on runtime trap/fallback.
    pub(crate) unsafe fn dispatch_kernel(
        &self,
        desc: &ComputeKernelDesc,
        in_ptr: *const u64,
        out_ptr: *mut u64,
        count: i64,
    ) -> Result<bool, String> {
        if desc.ptx_ptr.is_null() || desc.ptx_len == 0 {
            return Ok(false);
        }
        let mut guard = self.modules.lock().unwrap_or_else(|e| e.into_inner());
        if (self.api.cuCtxSetCurrent)(self.ctx) != 0 {
            return Err("cuCtxSetCurrent failed".to_string());
        }
        let cu_fn: CuFunction = if let Some(&cached) = guard.get(&desc.hash) {
            cached as CuFunction
        } else {
            let ptx_slice = std::slice::from_raw_parts(desc.ptx_ptr, desc.ptx_len);
            let ptx_c = CString::new(ptx_slice).map_err(|_| "invalid PTX NUL byte".to_string())?;
            let mut module: CuModule = std::ptr::null_mut();
            let mrc = (self.api.cuModuleLoadData)(&mut module, ptx_c.as_ptr() as *const c_void);
            if mrc != 0 || module.is_null() {
                return Err(format!("cuModuleLoadData failed ({})", mrc));
            }
            let kname = std::slice::from_raw_parts(desc.name_ptr, desc.name_len);
            let kname_c = CString::new(kname).map_err(|_| "invalid kernel name".to_string())?;
            let mut f: CuFunction = std::ptr::null_mut();
            let frc = (self.api.cuModuleGetFunction)(&mut f, module, kname_c.as_ptr());
            if frc != 0 || f.is_null() {
                return Err(format!("cuModuleGetFunction failed ({})", frc));
            }
            guard.insert(desc.hash, f as usize);
            f
        };

        let bytes = (count as usize)
            .checked_mul(8)
            .ok_or_else(|| "byte size overflow".to_string())?;
        struct DevBuf<'a>(&'a CudaApi, CuDevicePtr);
        impl Drop for DevBuf<'_> {
            fn drop(&mut self) {
                if self.1 != 0 {
                    unsafe {
                        let _ = (self.0.cuMemFree)(self.1);
                    }
                }
            }
        }
        let mut d_in: CuDevicePtr = 0;
        let mut d_out: CuDevicePtr = 0;
        let mut d_err: CuDevicePtr = 0;
        if (self.api.cuMemAlloc)(&mut d_in, bytes) != 0 {
            return Err("cuMemAlloc input failed".to_string());
        }
        let _g_in = DevBuf(&self.api, d_in);
        if (self.api.cuMemAlloc)(&mut d_out, bytes) != 0 {
            return Err("cuMemAlloc output failed".to_string());
        }
        let _g_out = DevBuf(&self.api, d_out);
        if (self.api.cuMemAlloc)(&mut d_err, 8) != 0 {
            return Err("cuMemAlloc err failed".to_string());
        }
        let _g_err = DevBuf(&self.api, d_err);

        let zero_err: u64 = 0;
        if (self.api.cuMemcpyHtoD)(d_in, in_ptr as *const c_void, bytes) != 0
            || (self.api.cuMemcpyHtoD)(d_err, &zero_err as *const u64 as *const c_void, 8) != 0
        {
            return Err("cuMemcpyHtoD failed".to_string());
        }

        let mut p_in = d_in;
        let mut p_out = d_out;
        let mut p_cnt = count as u64;
        let mut p_err = d_err;
        let mut params: [*mut c_void; 4] = [
            &mut p_in as *mut u64 as *mut c_void,
            &mut p_out as *mut u64 as *mut c_void,
            &mut p_cnt as *mut u64 as *mut c_void,
            &mut p_err as *mut u64 as *mut c_void,
        ];
        let block_x: c_uint = 256;
        let grid_x: c_uint = ((count as u64).div_ceil(block_x as u64))
            .try_into()
            .map_err(|_| "CUDA grid overflow".to_string())?;
        let lrc = (self.api.cuLaunchKernel)(
            cu_fn,
            grid_x,
            1,
            1,
            block_x,
            1,
            1,
            0,
            std::ptr::null_mut(),
            params.as_mut_ptr(),
            std::ptr::null_mut(),
        );
        if lrc != 0 || (self.api.cuCtxSynchronize)() != 0 {
            return Err("CUDA kernel execution failed".to_string());
        }

        let mut err_flag: u64 = 0;
        if (self.api.cuMemcpyDtoH)(&mut err_flag as *mut u64 as *mut c_void, d_err, 8) != 0 {
            return Err("cuMemcpyDtoH err failed".to_string());
        }
        if err_flag != 0 {
            // Preserve exact llmlang trap/panic behavior on CPU fallback.
            return Ok(false);
        }
        if (self.api.cuMemcpyDtoH)(out_ptr as *mut c_void, d_out, bytes) != 0 {
            return Err("cuMemcpyDtoH output failed".to_string());
        }
        Ok(true)
    }
}
