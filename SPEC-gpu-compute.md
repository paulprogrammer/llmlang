# Spec: GPU compute as a component library

Status: proposed for a future iteration. The broken OpenCL prototype (`opencl_dispatch.c`, `opencl_driver.c`) described below was removed in v0.8.0 (`8c15219`); future automatic vector/matrix hoisting (CPU SIMD, CUDA, Vulkan) is tracked in GitHub issue #27.

## 1. Problem

`map inst "field" func` has an OpenCL path in the core: the compiler
translates the mapped function into an OpenCL C kernel, and the runtime
offloads the column to a GPU through `opencl_dispatch.c` and a
`dlopen`ed driver (`src/runtime/driver_src/opencl_driver.c`, copied into
the build directory by `llm-clang`). Validated on December 16, 2026 on a
machine with an NVIDIA RTX 5070 (OpenCL 3.0 through the CUDA platform) and
an AMD Radeon 860M (Vulkan only, no OpenCL implementation installed), the
path never reaches the GPU:

1. **The compiler never emits it.** `translate_to_opencl` looks the mapped
   function up in `templates`, which holds only functions with expanding
   parameters (`symbol.rs:129`). Ordinary functions such as `add_one` are
   never found, so no test program contains an OpenCL call.
2. **The driver fails every call.** It defines `CL_MEM_WRITE_ONLY` as
   `1 << 3`, which is `CL_MEM_USE_HOST_PTR`; creating the output buffer
   fails with `-37` (`CL_INVALID_HOST_PTR`) and the driver returns 0.
   With the constant corrected (`1 << 1`) it runs on the 5070 and gives
   correct results for 20,000 and 10,000,000 elements.
3. **Even fixed, it loses to the CPU.** Every call creates a context and
   queue and compiles the kernel again: 0.2 to 0.3 s of setup, where the
   CPU loop adds 10,000,000 integers in a few milliseconds.
4. **Narrow and fragile.** One `long` column, one parameter, arithmetic
   and conditionals only, a 32-bit work-item index (`int id`), no error
   reporting (every failure is a silent 0).
5. **Loads code from the current directory.** If `libllm_opencl.so` is not
   on the library path, the runtime tries `./libllm_opencl.so`, relative
   to wherever the program runs. Anyone who can write there can put code
   into the process.
6. **Lives in the core.** Every program carries the dispatch code and the
   compiler's translation attempt, GPU or not; the other optional
   capabilities (databases, fetch, TLS, storage) are components.

## 2. Objective

A `gpu` component that a program opts into, which offloads column maps to
a GPU when, and only when, that is faster than the CPU loop, and which
produces exactly the results the CPU loop produces. Programs that do not
import it link none of it and run the CPU loop as today.

Success criteria:
- A program without `I gpu enabled` contains no GPU code and no attempt to
  load any GPU library (checked by `tests/link/run_link_tests.sh`).
- With the component, a map over 10,000,000 `int` cells on the RTX 5070
  runs faster end to end (transfer included) than the CPU loop, and below
  the offload threshold the CPU loop runs.
- For every supported operation, GPU and CPU results are identical,
  including overflow, division and comparison edge cases (section 6).
- No GPU failure (no device, driver missing, kernel build error, out of
  memory) changes a program's results; each is reported once on stderr
  and through `I gpu status`.

## 3. Component shape

Like `pg` and `duckdb`: `lib/gpu/` with `component.toml`, `gpu.llmi` and
the implementation. Per the Rust-first rule the implementation is Rust
(`rust = true`), loading the vendor library at run time by soname
(`libOpenCL.so.1`, the macOS OpenCL framework) so a binary built with the
component still runs on a machine without a GPU. The `opencl3` or
`cl-sys` crates provide the API definitions; the loader stays ours, so a
missing library is a fallback, not a link error.

```
lib/gpu/
  component.toml     name = "gpu", rust = true, init = "gpu_component_register"
  gpu.llmi           enabled, status, device, set_threshold
  Cargo.toml
  src/lib.rs         registration, configuration, the hook
  src/backend.rs     Backend trait; OpenCL implementation
  src/cache.rs       kernel and buffer caches
  src/cost.rs        offload decision
```

**Core hook.** The core keeps one function pointer,
`llm_gpu_map_hook`, set by the component's `init`, the way `fetch` and
`sqlite` register today. The compiler emits, for a translatable map:

```
if (llm_gpu_map_hook && llm_gpu_map_hook(&kernel_desc, in_col, out_col, count) == 1)
    skip the CPU loop
```

so a program without the component pays one predictable branch per map.
`opencl_dispatch.c`, `driver_src/opencl_driver.c` and the copy step in
`llm-clang` are removed.

**Opt-in.** `I gpu enabled` links the component (as `I pg enabled`
does). `LLM_GPU=off` disables offloading at run time; `LLM_GPU=require`
turns every fallback into a panic, for benchmarks and tests that must know
the GPU ran.

**Interface (`gpu.llmi`).**

| Symbol | Meaning |
|---|---|
| `enabled` | Links the component. |
| `status` | `"ready"`, `"no-device"`, `"disabled"` or the last error text. |
| `device` | Name of the selected device, or `""`. |
| `set_threshold n` | Minimum element count worth offloading (overrides the calibrated value). |

## 4. The proper GPU design

**Once per process.** The first offload selects a platform and device
(`LLM_GPU_DEVICE` substring match, otherwise the first GPU, never a CPU
device unless asked), creates one context and one command queue per
carrier thread, and keeps them until exit. Initialization runs on the
blocking pool so a task never stalls its carrier on driver start-up
(0.2 to 0.6 s measured).

**Kernel cache.** Kernels are compiled once per process and kept in a
map keyed by a hash of their source. The compiler already produces one
source string per map site, so a program compiles each kernel at most once.
Optionally (`LLM_GPU_CACHE_DIR`), compiled program binaries
(`clGetProgramInfo(CL_PROGRAM_BINARIES)`) are stored on disk keyed by
source hash plus device and driver version, so a restarted service skips
compilation.

**Buffers.** Device buffers are pooled per size class and reused across
calls; a column is copied in with one write and out with one read. Maps
that feed each other (`map (map x "a" f) "a" g`) are a later fusion step
(section 9), not part of the first version.

**Offload decision.** A map offloads only when
`count >= threshold`. The threshold is calibrated once per device at
first use (time a copy-in/kernel/copy-out round trip against the CPU loop
for a few sizes, pick the crossover) and can be set with
`LLM_GPU_MIN_ELEMENTS` or `set_threshold`. Until calibration finishes,
the CPU loop runs.

**Tasks.** An offload enqueues its work and parks the task, the way
`fetch` parks on a socket: an OpenCL event callback
(`clSetEventCallback`) wakes the task through `llm_task_wake`. Other
tasks keep the carrier busy while the GPU works.

**Kernels.** Generated per map site from the mapped function, with:
- named parameters and `$ x` references (the current translator handles
  only De Bruijn indices), `L` bindings, `?` conditionals, integer
  arithmetic, comparisons, `&` `|` `xor`, money arithmetic (fixed-point
  `i64`, the same scaling the CPU uses) and calls to other translatable
  functions (inlined);
- 64-bit indexing (`size_t id = get_global_id(0)`);
- several input columns of the same instance (`map` over a field whose
  function reads other fields through the row);
- `double` only when the device reports `cl_khr_fp64`; otherwise maps
  over float fields stay on the CPU.

The translator moves out of `codegen/expr.rs` into its own module, used
only when the program links the `gpu` component, and is tested on its own
(source in, kernel text out).

**Backends.** A `Backend` trait (select device, compile, allocate, run,
read back) with OpenCL as the first implementation. A Vulkan compute
backend (SPIR-V kernels) is the route to GPUs without an OpenCL driver,
such as this machine's Radeon 860M; it is listed in section 9, not built
in the first version. CUDA is not planned: NVIDIA's OpenCL 3.0 covers its
GPUs.

## 5. Failure handling

Every failure falls back to the CPU loop for that call, records the error
for `I gpu status`, and prints one line on stderr the first time:

| Failure | Behavior |
|---|---|
| No OpenCL library or no device | Component reports `no-device`; every map runs on the CPU; no further attempts. |
| Kernel build error | That map site is marked CPU-only for the rest of the process; the build log is kept for `status`. |
| Allocation or transfer error (device out of memory) | That call runs on the CPU; the next call tries again. |
| `LLM_GPU=require` and any of the above | Panic with the reason. |

**Panics.** A kernel cannot panic: the translator rejects `!`, and it
rejects any operation whose CPU behavior is a panic (division or modulo by
a value not proven non-zero) unless the kernel guards it: a guarded kernel
writes an error flag instead, and the host then reruns that map on the
CPU, where the panic happens normally and unwinds as
`SPEC-panic-unwinding.md` describes.

## 6. Correctness: identical results

The GPU must produce bit-identical output to the CPU loop:
- Integer arithmetic wraps on overflow in both (OpenCL C signed overflow
  is undefined, so kernels compute in `ulong` and convert back).
- Division and modulo truncate toward zero in both; by-zero is the guarded
  case in section 5.
- Comparisons produce 1 or 0, as `= < >` do in llmlang.
- Money operations use the CPU's exact scaling and rounding.

## 7. Security

- No library is ever loaded from the current directory or a relative path;
  vendor libraries load by soname or absolute framework path only.
- The component is linked into the program (Rust staticlib), so there is no
  separate driver file to replace.
- Kernel binaries in `LLM_GPU_CACHE_DIR` are keyed by hash and verified by
  hash on load; the directory must not be writable by others (checked; the
  cache is skipped if it is).

## 8. Testing

Runs in `llm-test` when the machine has an OpenCL device, and in CI through
PoCL (the portable OpenCL implementation, which runs kernels on the CPU)
so the path is exercised without a GPU.

**Positive**
- Equivalence: for each supported operation, randomized columns (including
  `i64` extremes, zero, negatives) mapped with `LLM_GPU=require` and with
  `LLM_GPU=off`; outputs must match exactly.
- The three existing map programs (`simd_perf_test`, `business`,
  `complex_soa_transform`) with `LLM_GPU=require`.
- Kernel cache: the second map at the same site compiles nothing (counted
  through `status`).
- Parking: two tasks, one offloading 10,000,000 cells, the other answering
  HTTP requests; the second keeps answering while the first waits.
- Threshold: a map below the threshold runs on the CPU (checked through
  `status`).

**Negative**
- `LLM_GPU=off`, or no device (simulated with an empty
  `OCL_ICD_VENDORS` directory): results identical, one warning line.
- A deliberately invalid kernel (test hook): falls back, that site stays
  on the CPU, `status` holds the build log.
- Division by zero in a mapped function: the CPU rerun panics with the
  usual message; with `LLM_GPU=require` it still panics (it never returns
  a wrong value).
- A program without `I gpu enabled`: no GPU symbols linked, no
  `libOpenCL` opened (checked with the link tests and an `openat` trace).
- A `libllm_opencl.so` planted in the working directory is never loaded.

**Performance (recorded, not pass/fail)**: crossover size and speedup on
the RTX 5070 and on PoCL, kept in the component's notes.

## 9. Phases

1. **Core cleanup.** Hook pointer in the core; compiler emits the hook
   call only for translatable maps; remove `opencl_dispatch.c`, the driver
   and the `llm-clang` copy step. CPU behavior unchanged.
2. **Component, OpenCL backend.** Once-per-process setup, kernel cache,
   buffer pool, fallbacks, `status`, the corrected translator with named
   parameters and 64-bit indexing; equivalence tests with PoCL in CI.
3. **Cost model and parking.** Calibration, threshold, event-callback
   parking; the performance record.
4. **Broader kernels.** Money, several columns, inlined calls, `double`
   where supported.
5. **Later.** Vulkan compute backend (reaches the Radeon 860M), fused map
   chains, on-disk kernel cache.

## 10. Assumptions to review

1. Opt-in per program (`I gpu enabled`); the compiler never offloads in a
   program that did not ask.
2. Bit-identical results to the CPU are required. Any operation that
   cannot meet that stays on the CPU.
3. OpenCL first; Vulkan compute second; CUDA not planned.
4. The component is Rust, loading the vendor library at run time; a
   machine without a GPU runs the same binary.
5. CI exercises the path with PoCL; real-GPU numbers come from development
   machines and are recorded, not enforced.
6. Map is the only offloaded operation in this spec. Filters (`flt`) and
   reductions are candidates for a later spec once the map path proves out.
