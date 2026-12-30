//! Dynamic Vulkan Compute backend for SPIR-V 1.3 kernels.
//! Loads only canonical system sonames / absolute paths via `dlopen(..., RTLD_NOW | RTLD_LOCAL)`.

use llm_rt_sys::raw::ComputeKernelDesc;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::Mutex;

#[cfg(target_os = "linux")]
const VULKAN_CANDIDATES: &[&[u8]] = &[b"libvulkan.so.1\0"];
#[cfg(target_os = "macos")]
const VULKAN_CANDIDATES: &[&[u8]] = &[
    b"/opt/homebrew/lib/libvulkan.1.dylib\0",
    b"/usr/local/lib/libvulkan.1.dylib\0",
    b"/usr/local/lib/libMoltenVK.dylib\0",
];
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const VULKAN_CANDIDATES: &[&[u8]] = &[];

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceFeatures {
    data: [u32; 55], // VkPhysicalDeviceFeatures has 55 VkBool32 fields
}

#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [c_char; 256],
    pipeline_cache_uuid: [u8; 16],
    limits: [u8; 512], // oversize scratch for remaining properties
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const VkPhysicalDeviceFeatures,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [[u32; 2]; 32],
    memory_heap_count: u32,
    memory_heaps: [u64; 32], // [size, flags] x 16 = 32 u64s
}

#[repr(C)]
struct VkBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
struct VkMemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: u32,
    p_immutable_samplers: *const c_void,
}

#[repr(C)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    p_bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
struct VkPipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    p_set_layouts: *const u64,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const c_void,
}

#[repr(C)]
struct VkShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    p_code: *const u32,
}

#[repr(C)]
struct VkPipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: u64,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}

#[repr(C)]
struct VkComputePipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: VkPipelineShaderStageCreateInfo,
    layout: u64,
    base_pipeline_handle: u64,
    base_pipeline_index: i32,
}

#[repr(C)]
struct VkDescriptorPoolSize {
    ty: u32,
    descriptor_count: u32,
}

#[repr(C)]
struct VkDescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
struct VkDescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: u64,
    descriptor_set_count: u32,
    p_set_layouts: *const u64,
}

#[repr(C)]
struct VkDescriptorBufferInfo {
    buffer: u64,
    offset: u64,
    range: u64,
}

#[repr(C)]
struct VkWriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: u64,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    p_image_info: *const c_void,
    p_buffer_info: *const VkDescriptorBufferInfo,
    p_texel_buffer_view: *const c_void,
}

#[repr(C)]
struct VkCommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

#[repr(C)]
struct VkCommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: u64,
    level: u32,
    command_buffer_count: u32,
}

#[repr(C)]
struct VkCommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_inheritance_info: *const c_void,
}

#[repr(C)]
struct VkSubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const u64,
    p_wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    p_command_buffers: *const *mut c_void,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const u64,
}

#[allow(non_snake_case)]
struct VkApi {
    _lib: *mut c_void,
    vkCreateInstance: unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> c_int,
    vkDestroyInstance: unsafe extern "C" fn(*mut c_void, *const c_void),
    vkEnumeratePhysicalDevices: unsafe extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> c_int,
    vkGetPhysicalDeviceProperties: unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties),
    vkGetPhysicalDeviceFeatures: unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDeviceFeatures),
    vkGetPhysicalDeviceQueueFamilyProperties: unsafe extern "C" fn(*mut c_void, *mut u32, *mut VkQueueFamilyProperties),
    vkGetPhysicalDeviceMemoryProperties: unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDeviceMemoryProperties),
    vkCreateDevice: unsafe extern "C" fn(*mut c_void, *const VkDeviceCreateInfo, *const c_void, *mut *mut c_void) -> c_int,
    vkGetDeviceQueue: unsafe extern "C" fn(*mut c_void, u32, u32, *mut *mut c_void),
    vkCreateDescriptorSetLayout: unsafe extern "C" fn(*mut c_void, *const VkDescriptorSetLayoutCreateInfo, *const c_void, *mut u64) -> c_int,
    vkCreatePipelineLayout: unsafe extern "C" fn(*mut c_void, *const VkPipelineLayoutCreateInfo, *const c_void, *mut u64) -> c_int,
    vkCreateShaderModule: unsafe extern "C" fn(*mut c_void, *const VkShaderModuleCreateInfo, *const c_void, *mut u64) -> c_int,
    vkDestroyShaderModule: unsafe extern "C" fn(*mut c_void, u64, *const c_void),
    vkCreateComputePipelines: unsafe extern "C" fn(*mut c_void, u64, u32, *const VkComputePipelineCreateInfo, *const c_void, *mut u64) -> c_int,
    vkCreateDescriptorPool: unsafe extern "C" fn(*mut c_void, *const VkDescriptorPoolCreateInfo, *const c_void, *mut u64) -> c_int,
    vkAllocateDescriptorSets: unsafe extern "C" fn(*mut c_void, *const VkDescriptorSetAllocateInfo, *mut u64) -> c_int,
    vkUpdateDescriptorSets: unsafe extern "C" fn(*mut c_void, u32, *const VkWriteDescriptorSet, u32, *const c_void),
    vkResetDescriptorPool: unsafe extern "C" fn(*mut c_void, u64, u32) -> c_int,
    vkCreateCommandPool: unsafe extern "C" fn(*mut c_void, *const VkCommandPoolCreateInfo, *const c_void, *mut u64) -> c_int,
    vkAllocateCommandBuffers: unsafe extern "C" fn(*mut c_void, *const VkCommandBufferAllocateInfo, *mut *mut c_void) -> c_int,
    vkFreeCommandBuffers: unsafe extern "C" fn(*mut c_void, u64, u32, *const *mut c_void),
    vkBeginCommandBuffer: unsafe extern "C" fn(*mut c_void, *const VkCommandBufferBeginInfo) -> c_int,
    vkEndCommandBuffer: unsafe extern "C" fn(*mut c_void) -> c_int,
    vkCmdBindPipeline: unsafe extern "C" fn(*mut c_void, u32, u64),
    vkCmdBindDescriptorSets: unsafe extern "C" fn(*mut c_void, u32, u64, u32, u32, *const u64, u32, *const u32),
    vkCmdDispatch: unsafe extern "C" fn(*mut c_void, u32, u32, u32),
    vkQueueSubmit: unsafe extern "C" fn(*mut c_void, u32, *const VkSubmitInfo, u64) -> c_int,
    vkQueueWaitIdle: unsafe extern "C" fn(*mut c_void) -> c_int,
    vkCreateBuffer: unsafe extern "C" fn(*mut c_void, *const VkBufferCreateInfo, *const c_void, *mut u64) -> c_int,
    vkDestroyBuffer: unsafe extern "C" fn(*mut c_void, u64, *const c_void),
    vkGetBufferMemoryRequirements: unsafe extern "C" fn(*mut c_void, u64, *mut VkMemoryRequirements),
    vkAllocateMemory: unsafe extern "C" fn(*mut c_void, *const VkMemoryAllocateInfo, *const c_void, *mut u64) -> c_int,
    vkFreeMemory: unsafe extern "C" fn(*mut c_void, u64, *const c_void),
    vkBindBufferMemory: unsafe extern "C" fn(*mut c_void, u64, u64, u64) -> c_int,
    vkMapMemory: unsafe extern "C" fn(*mut c_void, u64, u64, u64, u32, *mut *mut c_void) -> c_int,
    vkUnmapMemory: unsafe extern "C" fn(*mut c_void, u64),
}

unsafe impl Send for VkApi {}
unsafe impl Sync for VkApi {}

pub(crate) struct VulkanBackend {
    api: VkApi,
    device: *mut c_void,
    queue: *mut c_void,
    desc_set_layout: u64,
    pipeline_layout: u64,
    desc_pool: u64,
    cmd_pool: u64,
    mem_props: VkPhysicalDeviceMemoryProperties,
    supports_f64: bool,
    pub device_name: String,
    pipelines: Mutex<HashMap<u64, u64>>,
    exec_lock: Mutex<()>,
}

unsafe impl Send for VulkanBackend {}
unsafe impl Sync for VulkanBackend {}

unsafe fn load_sym<T>(lib: *mut c_void, name: &[u8]) -> Result<T, String> {
    let p = libc::dlsym(lib, name.as_ptr() as *const c_char);
    if p.is_null() {
        let s = CStr::from_bytes_with_nul_unchecked(name).to_string_lossy();
        return Err(format!("Vulkan missing symbol {}", s));
    }
    Ok(std::mem::transmute_copy(&p))
}

impl VulkanBackend {
    pub(crate) fn try_init() -> Result<Self, String> {
        unsafe {
            let mut lib: *mut c_void = std::ptr::null_mut();
            for cand in VULKAN_CANDIDATES {
                lib = libc::dlopen(cand.as_ptr() as *const c_char, libc::RTLD_NOW | libc::RTLD_LOCAL);
                if !lib.is_null() {
                    break;
                }
            }
            if lib.is_null() {
                return Err("Vulkan loader library not present".to_string());
            }

            let api = VkApi {
                _lib: lib,
                vkCreateInstance: load_sym(lib, b"vkCreateInstance\0")?,
                vkDestroyInstance: load_sym(lib, b"vkDestroyInstance\0")?,
                vkEnumeratePhysicalDevices: load_sym(lib, b"vkEnumeratePhysicalDevices\0")?,
                vkGetPhysicalDeviceProperties: load_sym(lib, b"vkGetPhysicalDeviceProperties\0")?,
                vkGetPhysicalDeviceFeatures: load_sym(lib, b"vkGetPhysicalDeviceFeatures\0")?,
                vkGetPhysicalDeviceQueueFamilyProperties: load_sym(lib, b"vkGetPhysicalDeviceQueueFamilyProperties\0")?,
                vkGetPhysicalDeviceMemoryProperties: load_sym(lib, b"vkGetPhysicalDeviceMemoryProperties\0")?,
                vkCreateDevice: load_sym(lib, b"vkCreateDevice\0")?,
                vkGetDeviceQueue: load_sym(lib, b"vkGetDeviceQueue\0")?,
                vkCreateDescriptorSetLayout: load_sym(lib, b"vkCreateDescriptorSetLayout\0")?,
                vkCreatePipelineLayout: load_sym(lib, b"vkCreatePipelineLayout\0")?,
                vkCreateShaderModule: load_sym(lib, b"vkCreateShaderModule\0")?,
                vkDestroyShaderModule: load_sym(lib, b"vkDestroyShaderModule\0")?,
                vkCreateComputePipelines: load_sym(lib, b"vkCreateComputePipelines\0")?,
                vkCreateDescriptorPool: load_sym(lib, b"vkCreateDescriptorPool\0")?,
                vkAllocateDescriptorSets: load_sym(lib, b"vkAllocateDescriptorSets\0")?,
                vkUpdateDescriptorSets: load_sym(lib, b"vkUpdateDescriptorSets\0")?,
                vkResetDescriptorPool: load_sym(lib, b"vkResetDescriptorPool\0")?,
                vkCreateCommandPool: load_sym(lib, b"vkCreateCommandPool\0")?,
                vkAllocateCommandBuffers: load_sym(lib, b"vkAllocateCommandBuffers\0")?,
                vkFreeCommandBuffers: load_sym(lib, b"vkFreeCommandBuffers\0")?,
                vkBeginCommandBuffer: load_sym(lib, b"vkBeginCommandBuffer\0")?,
                vkEndCommandBuffer: load_sym(lib, b"vkEndCommandBuffer\0")?,
                vkCmdBindPipeline: load_sym(lib, b"vkCmdBindPipeline\0")?,
                vkCmdBindDescriptorSets: load_sym(lib, b"vkCmdBindDescriptorSets\0")?,
                vkCmdDispatch: load_sym(lib, b"vkCmdDispatch\0")?,
                vkQueueSubmit: load_sym(lib, b"vkQueueSubmit\0")?,
                vkQueueWaitIdle: load_sym(lib, b"vkQueueWaitIdle\0")?,
                vkCreateBuffer: load_sym(lib, b"vkCreateBuffer\0")?,
                vkDestroyBuffer: load_sym(lib, b"vkDestroyBuffer\0")?,
                vkGetBufferMemoryRequirements: load_sym(lib, b"vkGetBufferMemoryRequirements\0")?,
                vkAllocateMemory: load_sym(lib, b"vkAllocateMemory\0")?,
                vkFreeMemory: load_sym(lib, b"vkFreeMemory\0")?,
                vkBindBufferMemory: load_sym(lib, b"vkBindBufferMemory\0")?,
                vkMapMemory: load_sym(lib, b"vkMapMemory\0")?,
                vkUnmapMemory: load_sym(lib, b"vkUnmapMemory\0")?,
            };

            let app_info = VkApplicationInfo {
                s_type: 0,
                p_next: std::ptr::null(),
                p_application_name: b"llmlang\0".as_ptr() as *const c_char,
                application_version: 1,
                p_engine_name: b"llmlang\0".as_ptr() as *const c_char,
                engine_version: 1,
                api_version: (1 << 22) | (1 << 12), // Vulkan 1.1 for SPIR-V 1.3
            };
            let inst_info = VkInstanceCreateInfo {
                s_type: 1,
                p_next: std::ptr::null(),
                flags: 0,
                p_application_info: &app_info,
                enabled_layer_count: 0,
                pp_enabled_layer_names: std::ptr::null(),
                enabled_extension_count: 0,
                pp_enabled_extension_names: std::ptr::null(),
            };
            let mut instance: *mut c_void = std::ptr::null_mut();
            if (api.vkCreateInstance)(&inst_info, std::ptr::null(), &mut instance) != 0
                || instance.is_null()
            {
                return Err("vkCreateInstance failed".to_string());
            }

            let mut dev_count: u32 = 0;
            let _ = (api.vkEnumeratePhysicalDevices)(instance, &mut dev_count, std::ptr::null_mut());
            if dev_count == 0 {
                (api.vkDestroyInstance)(instance, std::ptr::null());
                return Err("no Vulkan physical devices found".to_string());
            }
            let mut phys_devs = vec![std::ptr::null_mut(); dev_count as usize];
            if (api.vkEnumeratePhysicalDevices)(instance, &mut dev_count, phys_devs.as_mut_ptr()) != 0 {
                (api.vkDestroyInstance)(instance, std::ptr::null());
                return Err("vkEnumeratePhysicalDevices failed".to_string());
            }

            // Pick best compute device with shaderInt64 support (field index 39 in VkPhysicalDeviceFeatures).
            let mut chosen: Option<(*mut c_void, u32, bool, String, u32)> = None;
            for pd in phys_devs {
                let mut props: VkPhysicalDeviceProperties = std::mem::zeroed();
                let mut feats: VkPhysicalDeviceFeatures = std::mem::zeroed();
                (api.vkGetPhysicalDeviceProperties)(pd, &mut props);
                (api.vkGetPhysicalDeviceFeatures)(pd, &mut feats);
                if feats.data[39] == 0 {
                    continue; // shaderInt64 required
                }
                let has_f64 = feats.data[38] != 0; // shaderFloat64
                let mut qf_cnt: u32 = 0;
                (api.vkGetPhysicalDeviceQueueFamilyProperties)(pd, &mut qf_cnt, std::ptr::null_mut());
                let mut qfs = vec![std::mem::zeroed::<VkQueueFamilyProperties>(); qf_cnt as usize];
                (api.vkGetPhysicalDeviceQueueFamilyProperties)(pd, &mut qf_cnt, qfs.as_mut_ptr());
                let Some(qidx) = qfs.iter().position(|q| (q.queue_flags & 0x2) != 0) else {
                    continue;
                };
                let score = match props.device_type {
                    2 => 4, // DISCRETE_GPU
                    1 => 3, // INTEGRATED_GPU
                    3 => 2, // VIRTUAL_GPU
                    _ => 1,
                };
                let dname = CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy().into_owned();
                if chosen.as_ref().map_or(true, |c| score > c.4) {
                    chosen = Some((pd, qidx as u32, has_f64, dname, score));
                }
            }

            let Some((phys_dev, q_family, supports_f64, device_name, _)) = chosen else {
                (api.vkDestroyInstance)(instance, std::ptr::null());
                return Err("no Vulkan compute device supporting shaderInt64".to_string());
            };

            let mut mem_props: VkPhysicalDeviceMemoryProperties = std::mem::zeroed();
            (api.vkGetPhysicalDeviceMemoryProperties)(phys_dev, &mut mem_props);

            let mut req_feats: VkPhysicalDeviceFeatures = std::mem::zeroed();
            req_feats.data[39] = 1; // shaderInt64
            if supports_f64 {
                req_feats.data[38] = 1;
            }
            let prio: f32 = 1.0;
            let qinfo = VkDeviceQueueCreateInfo {
                s_type: 2,
                p_next: std::ptr::null(),
                flags: 0,
                queue_family_index: q_family,
                queue_count: 1,
                p_queue_priorities: &prio,
            };
            let dinfo = VkDeviceCreateInfo {
                s_type: 3,
                p_next: std::ptr::null(),
                flags: 0,
                queue_create_info_count: 1,
                p_queue_create_infos: &qinfo,
                enabled_layer_count: 0,
                pp_enabled_layer_names: std::ptr::null(),
                enabled_extension_count: 0,
                pp_enabled_extension_names: std::ptr::null(),
                p_enabled_features: &req_feats,
            };
            let mut device: *mut c_void = std::ptr::null_mut();
            if (api.vkCreateDevice)(phys_dev, &dinfo, std::ptr::null(), &mut device) != 0
                || device.is_null()
            {
                (api.vkDestroyInstance)(instance, std::ptr::null());
                return Err("vkCreateDevice failed".to_string());
            }
            let mut queue: *mut c_void = std::ptr::null_mut();
            (api.vkGetDeviceQueue)(device, q_family, 0, &mut queue);

            let bindings = [
                VkDescriptorSetLayoutBinding { binding: 0, descriptor_type: 7, descriptor_count: 1, stage_flags: 0x20, p_immutable_samplers: std::ptr::null() },
                VkDescriptorSetLayoutBinding { binding: 1, descriptor_type: 7, descriptor_count: 1, stage_flags: 0x20, p_immutable_samplers: std::ptr::null() },
                VkDescriptorSetLayoutBinding { binding: 2, descriptor_type: 7, descriptor_count: 1, stage_flags: 0x20, p_immutable_samplers: std::ptr::null() },
            ];
            let dsl_info = VkDescriptorSetLayoutCreateInfo {
                s_type: 32,
                p_next: std::ptr::null(),
                flags: 0,
                binding_count: 3,
                p_bindings: bindings.as_ptr(),
            };
            let mut desc_set_layout = 0u64;
            if (api.vkCreateDescriptorSetLayout)(device, &dsl_info, std::ptr::null(), &mut desc_set_layout) != 0 {
                return Err("vkCreateDescriptorSetLayout failed".to_string());
            }
            let pl_info = VkPipelineLayoutCreateInfo {
                s_type: 30,
                p_next: std::ptr::null(),
                flags: 0,
                set_layout_count: 1,
                p_set_layouts: &desc_set_layout,
                push_constant_range_count: 0,
                p_push_constant_ranges: std::ptr::null(),
            };
            let mut pipeline_layout = 0u64;
            if (api.vkCreatePipelineLayout)(device, &pl_info, std::ptr::null(), &mut pipeline_layout) != 0 {
                return Err("vkCreatePipelineLayout failed".to_string());
            }
            let pool_sz = VkDescriptorPoolSize { ty: 7, descriptor_count: 3 };
            let dp_info = VkDescriptorPoolCreateInfo {
                s_type: 33,
                p_next: std::ptr::null(),
                flags: 0,
                max_sets: 1,
                pool_size_count: 1,
                p_pool_sizes: &pool_sz,
            };
            let mut desc_pool = 0u64;
            if (api.vkCreateDescriptorPool)(device, &dp_info, std::ptr::null(), &mut desc_pool) != 0 {
                return Err("vkCreateDescriptorPool failed".to_string());
            }
            let cp_info = VkCommandPoolCreateInfo {
                s_type: 39,
                p_next: std::ptr::null(),
                flags: 0x2,
                queue_family_index: q_family,
            };
            let mut cmd_pool = 0u64;
            if (api.vkCreateCommandPool)(device, &cp_info, std::ptr::null(), &mut cmd_pool) != 0 {
                return Err("vkCreateCommandPool failed".to_string());
            }

            Ok(Self {
                api,
                device,
                queue,
                desc_set_layout,
                pipeline_layout,
                desc_pool,
                cmd_pool,
                mem_props,
                supports_f64,
                device_name,
                pipelines: Mutex::new(HashMap::new()),
                exec_lock: Mutex::new(()),
            })
        }
    }

    fn find_host_mem_type(&self, type_bits: u32) -> Option<u32> {
        // HOST_VISIBLE | HOST_COHERENT = 0x6
        for i in 0..self.mem_props.memory_type_count.min(32) {
            if (type_bits & (1u32 << i)) != 0 && (self.mem_props.memory_types[i as usize][0] & 0x6) == 0x6 {
                return Some(i);
            }
        }
        None
    }

    unsafe fn alloc_buffer(&self, size: u64) -> Result<(u64, u64), String> {
        let binfo = VkBufferCreateInfo {
            s_type: 12,
            p_next: std::ptr::null(),
            flags: 0,
            size: size.max(16),
            usage: 0x20, // STORAGE_BUFFER_BIT
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: std::ptr::null(),
        };
        let mut buf = 0u64;
        if (self.api.vkCreateBuffer)(self.device, &binfo, std::ptr::null(), &mut buf) != 0 {
            return Err("vkCreateBuffer failed".to_string());
        }
        let mut req: VkMemoryRequirements = std::mem::zeroed();
        (self.api.vkGetBufferMemoryRequirements)(self.device, buf, &mut req);
        let Some(mtype) = self.find_host_mem_type(req.memory_type_bits) else {
            (self.api.vkDestroyBuffer)(self.device, buf, std::ptr::null());
            return Err("no host-visible Vulkan memory type".to_string());
        };
        let ainfo = VkMemoryAllocateInfo {
            s_type: 5,
            p_next: std::ptr::null(),
            allocation_size: req.size,
            memory_type_index: mtype,
        };
        let mut mem = 0u64;
        if (self.api.vkAllocateMemory)(self.device, &ainfo, std::ptr::null(), &mut mem) != 0 {
            (self.api.vkDestroyBuffer)(self.device, buf, std::ptr::null());
            return Err("vkAllocateMemory failed".to_string());
        }
        if (self.api.vkBindBufferMemory)(self.device, buf, mem, 0) != 0 {
            (self.api.vkFreeMemory)(self.device, mem, std::ptr::null());
            (self.api.vkDestroyBuffer)(self.device, buf, std::ptr::null());
            return Err("vkBindBufferMemory failed".to_string());
        }
        Ok((buf, mem))
    }

    pub(crate) unsafe fn dispatch_kernel(
        &self,
        desc: &ComputeKernelDesc,
        in_ptr: *const u64,
        out_ptr: *mut u64,
        count: i64,
    ) -> Result<bool, String> {
        if desc.spirv_ptr.is_null() || desc.spirv_words == 0 {
            return Ok(false);
        }
        if desc.elem_ty == 1 && !self.supports_f64 {
            return Ok(false);
        }
        let pipeline = {
            let mut cache = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&p) = cache.get(&desc.hash) {
                p
            } else {
                let sm_info = VkShaderModuleCreateInfo {
                    s_type: 16,
                    p_next: std::ptr::null(),
                    flags: 0,
                    code_size: desc.spirv_words * 4,
                    p_code: desc.spirv_ptr,
                };
                let mut sm = 0u64;
                if (self.api.vkCreateShaderModule)(self.device, &sm_info, std::ptr::null(), &mut sm) != 0 {
                    return Err("vkCreateShaderModule failed".to_string());
                }
                let cp_info = VkComputePipelineCreateInfo {
                    s_type: 29,
                    p_next: std::ptr::null(),
                    flags: 0,
                    stage: VkPipelineShaderStageCreateInfo {
                        s_type: 18,
                        p_next: std::ptr::null(),
                        flags: 0,
                        stage: 0x20,
                        module: sm,
                        p_name: b"main\0".as_ptr() as *const c_char,
                        p_specialization_info: std::ptr::null(),
                    },
                    layout: self.pipeline_layout,
                    base_pipeline_handle: 0,
                    base_pipeline_index: -1,
                };
                let mut pipe = 0u64;
                let rc = (self.api.vkCreateComputePipelines)(self.device, 0, 1, &cp_info, std::ptr::null(), &mut pipe);
                (self.api.vkDestroyShaderModule)(self.device, sm, std::ptr::null());
                if rc != 0 {
                    return Err(format!("vkCreateComputePipelines failed ({})", rc));
                }
                cache.insert(desc.hash, pipe);
                pipe
            }
        };

        let bytes = (count as u64) * 8;
        let (in_buf, in_mem) = self.alloc_buffer(bytes)?;
        let (out_buf, out_mem) = match self.alloc_buffer(bytes) {
            Ok(x) => x,
            Err(e) => {
                (self.api.vkDestroyBuffer)(self.device, in_buf, std::ptr::null());
                (self.api.vkFreeMemory)(self.device, in_mem, std::ptr::null());
                return Err(e);
            }
        };
        let (meta_buf, meta_mem) = match self.alloc_buffer(16) {
            Ok(x) => x,
            Err(e) => {
                (self.api.vkDestroyBuffer)(self.device, in_buf, std::ptr::null());
                (self.api.vkFreeMemory)(self.device, in_mem, std::ptr::null());
                (self.api.vkDestroyBuffer)(self.device, out_buf, std::ptr::null());
                (self.api.vkFreeMemory)(self.device, out_mem, std::ptr::null());
                return Err(e);
            }
        };

        let res = (|| -> Result<bool, String> {
            let mut p_in: *mut c_void = std::ptr::null_mut();
            if (self.api.vkMapMemory)(self.device, in_mem, 0, bytes, 0, &mut p_in) != 0 {
                return Err("vkMapMemory input failed".to_string());
            }
            std::ptr::copy_nonoverlapping(in_ptr as *const u8, p_in as *mut u8, bytes as usize);
            (self.api.vkUnmapMemory)(self.device, in_mem);

            let mut p_meta: *mut c_void = std::ptr::null_mut();
            if (self.api.vkMapMemory)(self.device, meta_mem, 0, 16, 0, &mut p_meta) != 0 {
                return Err("vkMapMemory meta failed".to_string());
            }
            let meta_slice = std::slice::from_raw_parts_mut(p_meta as *mut u64, 2);
            meta_slice[0] = count as u64;
            meta_slice[1] = 0;
            (self.api.vkUnmapMemory)(self.device, meta_mem);

            let _guard = self.exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = (self.api.vkResetDescriptorPool)(self.device, self.desc_pool, 0);
            let ds_alloc = VkDescriptorSetAllocateInfo {
                s_type: 34,
                p_next: std::ptr::null(),
                descriptor_pool: self.desc_pool,
                descriptor_set_count: 1,
                p_set_layouts: &self.desc_set_layout,
            };
            let mut ds = 0u64;
            if (self.api.vkAllocateDescriptorSets)(self.device, &ds_alloc, &mut ds) != 0 {
                return Err("vkAllocateDescriptorSets failed".to_string());
            }
            let bi0 = VkDescriptorBufferInfo { buffer: in_buf, offset: 0, range: bytes.max(8) };
            let bi1 = VkDescriptorBufferInfo { buffer: out_buf, offset: 0, range: bytes.max(8) };
            let bi2 = VkDescriptorBufferInfo { buffer: meta_buf, offset: 0, range: 16 };
            let writes = [
                VkWriteDescriptorSet { s_type: 35, p_next: std::ptr::null(), dst_set: ds, dst_binding: 0, dst_array_element: 0, descriptor_count: 1, descriptor_type: 7, p_image_info: std::ptr::null(), p_buffer_info: &bi0, p_texel_buffer_view: std::ptr::null() },
                VkWriteDescriptorSet { s_type: 35, p_next: std::ptr::null(), dst_set: ds, dst_binding: 1, dst_array_element: 0, descriptor_count: 1, descriptor_type: 7, p_image_info: std::ptr::null(), p_buffer_info: &bi1, p_texel_buffer_view: std::ptr::null() },
                VkWriteDescriptorSet { s_type: 35, p_next: std::ptr::null(), dst_set: ds, dst_binding: 2, dst_array_element: 0, descriptor_count: 1, descriptor_type: 7, p_image_info: std::ptr::null(), p_buffer_info: &bi2, p_texel_buffer_view: std::ptr::null() },
            ];
            (self.api.vkUpdateDescriptorSets)(self.device, 3, writes.as_ptr(), 0, std::ptr::null());

            let cb_alloc = VkCommandBufferAllocateInfo {
                s_type: 40,
                p_next: std::ptr::null(),
                command_pool: self.cmd_pool,
                level: 0,
                command_buffer_count: 1,
            };
            let mut cb: *mut c_void = std::ptr::null_mut();
            if (self.api.vkAllocateCommandBuffers)(self.device, &cb_alloc, &mut cb) != 0 {
                return Err("vkAllocateCommandBuffers failed".to_string());
            }
            let begin = VkCommandBufferBeginInfo { s_type: 42, p_next: std::ptr::null(), flags: 0x1, p_inheritance_info: std::ptr::null() };
            (self.api.vkBeginCommandBuffer)(cb, &begin);
            (self.api.vkCmdBindPipeline)(cb, 1, pipeline);
            (self.api.vkCmdBindDescriptorSets)(cb, 1, self.pipeline_layout, 0, 1, &ds, 0, std::ptr::null());
            let groups = ((count as u64).div_ceil(64)).try_into().unwrap_or(1u32);
            (self.api.vkCmdDispatch)(cb, groups, 1, 1);
            (self.api.vkEndCommandBuffer)(cb);

            let sub = VkSubmitInfo {
                s_type: 4,
                p_next: std::ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: std::ptr::null(),
                p_wait_dst_stage_mask: std::ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cb,
                signal_semaphore_count: 0,
                p_signal_semaphores: std::ptr::null(),
            };
            let qrc = (self.api.vkQueueSubmit)(self.queue, 1, &sub, 0);
            let wrc = (self.api.vkQueueWaitIdle)(self.queue);
            (self.api.vkFreeCommandBuffers)(self.device, self.cmd_pool, 1, &cb);
            if qrc != 0 || wrc != 0 {
                return Err("vkQueueSubmit failed".to_string());
            }

            let mut p_meta_out: *mut c_void = std::ptr::null_mut();
            if (self.api.vkMapMemory)(self.device, meta_mem, 0, 16, 0, &mut p_meta_out) != 0 {
                return Err("vkMapMemory meta read failed".to_string());
            }
            let err_flag = std::slice::from_raw_parts(p_meta_out as *const u64, 2)[1];
            (self.api.vkUnmapMemory)(self.device, meta_mem);
            if err_flag != 0 {
                return Ok(false);
            }

            let mut p_out: *mut c_void = std::ptr::null_mut();
            if (self.api.vkMapMemory)(self.device, out_mem, 0, bytes, 0, &mut p_out) != 0 {
                return Err("vkMapMemory output failed".to_string());
            }
            std::ptr::copy_nonoverlapping(p_out as *const u8, out_ptr as *mut u8, bytes as usize);
            (self.api.vkUnmapMemory)(self.device, out_mem);
            Ok(true)
        })();

        (self.api.vkDestroyBuffer)(self.device, in_buf, std::ptr::null());
        (self.api.vkFreeMemory)(self.device, in_mem, std::ptr::null());
        (self.api.vkDestroyBuffer)(self.device, out_buf, std::ptr::null());
        (self.api.vkFreeMemory)(self.device, out_mem, std::ptr::null());
        (self.api.vkDestroyBuffer)(self.device, meta_buf, std::ptr::null());
        (self.api.vkFreeMemory)(self.device, meta_mem, std::ptr::null());
        res
    }
}
