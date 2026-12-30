//! compute: opt-in CUDA PTX 7.0 & Vulkan SPIR-V 1.3 offload component for
//! hoisted pure scalar `map` kernels, with transparent LLVM CPU SIMD fallback.

use llm_rt_sys as rt;
use llm_rt_sys::raw::ComputeKernelDesc;
use std::ffi::c_int;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
extern crate llm_memory;

mod cuda;
mod vulkan;

use cuda::CudaBackend;
use vulkan::VulkanBackend;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComputeMode {
    Auto,
    Cpu,
    Simd,
    Cuda,
    Vulkan,
    Off,
    Require,
}

impl ComputeMode {
    pub(crate) fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "cpu" => ComputeMode::Cpu,
            "simd" => ComputeMode::Simd,
            "cuda" => ComputeMode::Cuda,
            "vulkan" => ComputeMode::Vulkan,
            "off" => ComputeMode::Off,
            "require" => ComputeMode::Require,
            _ => ComputeMode::Auto,
        }
    }
}

enum SelectedBackend {
    Cuda(CudaBackend),
    Vulkan(VulkanBackend),
    None,
}

struct ComputeRuntime {
    mode: ComputeMode,
    backend: SelectedBackend,
    backend_name: &'static str,
    device_name: String,
    status: String,
}

static RUNTIME: OnceLock<ComputeRuntime> = OnceLock::new();
static THRESHOLD: OnceLock<AtomicI64> = OnceLock::new();
static DISPATCHED: AtomicU64 = AtomicU64::new(0);
static CPU_FALLBACK: AtomicU64 = AtomicU64::new(0);
static TRAPPED_FALLBACKS: AtomicU64 = AtomicU64::new(0);
static LAST_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn threshold_atom() -> &'static AtomicI64 {
    THRESHOLD.get_or_init(|| {
        let initial = rt::util::env_long("LLM_COMPUTE_MIN_ELEMENTS", 65536, 1, i64::MAX);
        AtomicI64::new(initial)
    })
}

fn set_last_error(msg: Option<String>) {
    let lock = LAST_ERROR.get_or_init(|| Mutex::new(None));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = msg;
}

fn runtime() -> &'static ComputeRuntime {
    RUNTIME.get_or_init(|| {
        let mode_str = std::env::var("LLM_COMPUTE").unwrap_or_else(|_| "auto".to_string());
        let mode = ComputeMode::from_str(&mode_str);
        match mode {
            ComputeMode::Off => ComputeRuntime {
                mode,
                backend: SelectedBackend::None,
                backend_name: "cpu",
                device_name: String::new(),
                status: "disabled".to_string(),
            },
            ComputeMode::Cpu | ComputeMode::Simd => ComputeRuntime {
                mode,
                backend: SelectedBackend::None,
                backend_name: "simd",
                device_name: "CPU SIMD".to_string(),
                status: "ready".to_string(),
            },
            ComputeMode::Cuda => match CudaBackend::try_init() {
                Ok(c) => {
                    let dev = c.device_name.clone();
                    ComputeRuntime {
                        mode,
                        backend: SelectedBackend::Cuda(c),
                        backend_name: "cuda",
                        device_name: dev,
                        status: "ready".to_string(),
                    }
                }
                Err(e) => ComputeRuntime {
                    mode,
                    backend: SelectedBackend::None,
                    backend_name: "simd",
                    device_name: "CPU SIMD".to_string(),
                    status: format!("no-device: {}", e),
                },
            },
            ComputeMode::Vulkan => match VulkanBackend::try_init() {
                Ok(v) => {
                    let dev = v.device_name.clone();
                    ComputeRuntime {
                        mode,
                        backend: SelectedBackend::Vulkan(v),
                        backend_name: "vulkan",
                        device_name: dev,
                        status: "ready".to_string(),
                    }
                }
                Err(e) => ComputeRuntime {
                    mode,
                    backend: SelectedBackend::None,
                    backend_name: "simd",
                    device_name: "CPU SIMD".to_string(),
                    status: format!("no-device: {}", e),
                },
            },
            ComputeMode::Auto | ComputeMode::Require => {
                if let Ok(c) = CudaBackend::try_init() {
                    let dev = c.device_name.clone();
                    ComputeRuntime {
                        mode,
                        backend: SelectedBackend::Cuda(c),
                        backend_name: "cuda",
                        device_name: dev,
                        status: "ready".to_string(),
                    }
                } else if let Ok(v) = VulkanBackend::try_init() {
                    let dev = v.device_name.clone();
                    ComputeRuntime {
                        mode,
                        backend: SelectedBackend::Vulkan(v),
                        backend_name: "vulkan",
                        device_name: dev,
                        status: "ready".to_string(),
                    }
                } else {
                    ComputeRuntime {
                        mode,
                        backend: SelectedBackend::None,
                        backend_name: "simd",
                        device_name: "CPU SIMD".to_string(),
                        status: "no-device".to_string(),
                    }
                }
            }
        }
    })
}

unsafe extern "C" fn compute_try_map_hook(
    desc: *const ComputeKernelDesc,
    in_ptr: *const u64,
    out_ptr: *mut u64,
    count: i64,
) -> c_int {
    if desc.is_null() || in_ptr.is_null() || out_ptr.is_null() || count <= 0 {
        return 0;
    }
    let rt_state = runtime();
    let thresh = threshold_atom().load(Ordering::Relaxed);
    if rt_state.mode == ComputeMode::Off
        || rt_state.mode == ComputeMode::Cpu
        || rt_state.mode == ComputeMode::Simd
        || count < thresh
    {
        CPU_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let d = &*desc;
    let res = match &rt_state.backend {
        SelectedBackend::Cuda(c) => c.dispatch_kernel(d, in_ptr, out_ptr, count),
        SelectedBackend::Vulkan(v) => v.dispatch_kernel(d, in_ptr, out_ptr, count),
        SelectedBackend::None => {
            CPU_FALLBACK.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
    };
    match res {
        Ok(true) => {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
            1
        }
        Ok(false) => {
            TRAPPED_FALLBACKS.fetch_add(1, Ordering::Relaxed);
            CPU_FALLBACK.fetch_add(1, Ordering::Relaxed);
            0
        }
        Err(msg) => {
            set_last_error(Some(msg));
            CPU_FALLBACK.fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn compute_register() {
    rt::register_compute_map_hook(compute_try_map_hook);
}

#[no_mangle]
pub extern "C" fn compute_enabled() -> i64 {
    1
}

#[no_mangle]
pub extern "C" fn compute_backend() -> i64 {
    rt::guard("compute_backend", 0, || {
        rt::clear_error();
        rt::new_string(runtime().backend_name)
    })
}

#[no_mangle]
pub extern "C" fn compute_device() -> i64 {
    rt::guard("compute_device", 0, || {
        rt::clear_error();
        rt::new_string(&runtime().device_name)
    })
}

#[no_mangle]
pub extern "C" fn compute_status() -> i64 {
    rt::guard("compute_status", 0, || {
        rt::clear_error();
        let last = LAST_ERROR
            .get()
            .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
        let s = last.unwrap_or_else(|| runtime().status.clone());
        rt::new_string(&s)
    })
}

#[no_mangle]
pub extern "C" fn compute_set_threshold(min_elems: i64) -> i64 {
    rt::guard("compute_set_threshold", 0, || {
        if min_elems < 1 {
            rt::set_error(400, "compute set_threshold: min_elems must be >= 1");
            return 0;
        }
        rt::clear_error();
        threshold_atom().store(min_elems, Ordering::Relaxed);
        1
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[no_mangle]
pub extern "C" fn compute_stats() -> i64 {
    rt::guard("compute_stats", 0, || {
        rt::clear_error();
        let rt_state = runtime();
        let thresh = threshold_atom().load(Ordering::Relaxed);
        let disp = DISPATCHED.load(Ordering::Relaxed);
        let fb = CPU_FALLBACK.load(Ordering::Relaxed);
        let trap_fb = TRAPPED_FALLBACKS.load(Ordering::Relaxed);
        let json = format!(
            "{{\"backend\":{},\"device\":{},\"threshold\":{},\"dispatched\":{},\"cpu_fallback\":{},\"trapped_fallbacks\":{}}}",
            json_escape(rt_state.backend_name),
            json_escape(&rt_state.device_name),
            thresh,
            disp,
            fb,
            trap_fb
        );
        rt::new_string(&json)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parsing_and_threshold_bounds() {
        assert_eq!(ComputeMode::from_str("auto"), ComputeMode::Auto);
        assert_eq!(ComputeMode::from_str("CUDA"), ComputeMode::Cuda);
        assert_eq!(ComputeMode::from_str("vulkan"), ComputeMode::Vulkan);
        assert_eq!(ComputeMode::from_str("simd"), ComputeMode::Simd);
        assert_eq!(ComputeMode::from_str("off"), ComputeMode::Off);
        assert_eq!(ComputeMode::from_str("require"), ComputeMode::Require);
        assert_eq!(ComputeMode::from_str("unknown"), ComputeMode::Auto);

        assert_eq!(compute_enabled(), 1);
        assert_eq!(compute_set_threshold(0), 0);
        assert_eq!(compute_set_threshold(1024), 1);
        assert_eq!(threshold_atom().load(Ordering::Relaxed), 1024);
    }

    #[test]
    fn hook_falls_back_safely_without_gpu() {
        let mut out = [0u64; 4];
        let inp = [1u64, 2, 3, 4];
        let desc = ComputeKernelDesc {
            hash: 1,
            elem_ty: 0,
            may_trap: 0,
            ptx_ptr: std::ptr::null(),
            ptx_len: 0,
            spirv_ptr: std::ptr::null(),
            spirv_words: 0,
            name_ptr: std::ptr::null(),
            name_len: 0,
        };
        let rc = unsafe { compute_try_map_hook(&desc, inp.as_ptr(), out.as_mut_ptr(), 4) };
        assert_eq!(rc, 0);
    }
}
