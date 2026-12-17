# TODO

Items discussed and agreed or proposed, not yet built. Ordered by priority within each section; each line names where the detail lives. Finished work goes in `CHANGELOG.md`, not here.

## Decisions needed first

- **Review the db helper assumptions.** `SPEC-db-helpers.md` section 9. The biggest guess is that `jn` is an in-memory inner join; left-wins on field-name clashes and no quoting of column names (Postgres lower-cases them) are the next ones.
- **`sp` and empty fields.** It skips empty fields, which path routing depends on. If CSV semantics are wanted, add a separate operator instead of changing `sp`.
- **Floats from external functions** (maturity finding #9). Calls into C or Rust cannot return a double, so `json get_float` comes back as an integer. Either teach codegen a float-returning FFI convention, or adopt the money fixed-point convention for these values. `maturity_report.md`.
- **Thread-pool shutdown** (maturity finding #37, remainder). Decide what happens to queued work at exit: drain, cancel, or abandon.

## Memory model

- **Tag runtime values.** Carry each value's kind in the object header so the runtime never guesses whether an integer is a pointer. That removes the pointer-floor heuristic in `llm_drop`/`llm_dup` and the memory-reading probes (`db_param_kind`, `llm_rt_probe`). Touches nearly every runtime file, so do it together with the Rust port below.
- **Make typed parameters the norm.** Soft path first: warn on any parameter whose ownership comes from inference rather than a declared type, then require types once the warnings are gone (about 150 functions across tests and libraries). Add declared or inferred return types so a function result is never "unknown" at the next call.

## Rust-first runtime

New runtime code is Rust unless a C dependency forces otherwise. The C share grew to 8,482 lines against 10,387 of Rust; port in this order:

1. **No C dependency:** `store`, `store_file`, `spool`, `join`, `bytes` (about 1,800 lines) into `lib/llm-components`. Existing tests carry over unchanged.
2. **Database and network glue:** `pg`, `duckdb`, `sqlite`, `fetch`, on the same C libraries through Rust bindings (FIPS-capable status unchanged).
3. **Core, together with value tagging:** reference counting and memory, `json` (serde_json replaces cJSON), the database dispatcher, `http_server`, `tasks`.
4. **Stays in C or is deleted:** the OpenCL loader (until the GPU component replaces it) and the unused Redis and Mongo stub drivers.

## GPU compute

`SPEC-gpu-compute.md`, phases 1 to 5. The current OpenCL path never runs on the GPU:

- **Wrong flag constant.** The driver defines `CL_MEM_WRITE_ONLY` as `1<<3`, which is `CL_MEM_USE_HOST_PTR`, so every call fails with -37 and falls back to the CPU. Verified on the RTX 5070: with the constant fixed, the kernel runs correctly for 20k and 10M elements.
- **Kernels never generated.** The compiler only translates template functions, so no kernel is produced for ordinary functions.
- **Library loaded from the working directory.** The runtime falls back to loading `./libllm_opencl.so` relative to the working directory. Remove that lookup or pin it to the executable's directory.

Later phases: OpenCL component with kernel cache and cost model, then a Vulkan backend (reaches the Radeon 860M, which has no OpenCL).

## Runtime and platform

- **aarch64 BTI/PAC markings** in `ctx_aarch64.S` (`bti c` landing pads and the GNU property note), or hardened builds with `-mbranch-protection` silently lose BTI for the whole binary.
- **macOS verification** of the `.S` files (Mach-O branches are written, not yet assembled on a Mac; CI only).
- **Per-task floating-point control state on aarch64 and riscv64.** Only x86-64 saves it per task today (MXCSR, x87 control word); on the others a task that changes the rounding mode changes it for every task on that carrier. Nothing in llmlang changes it today.
- **HTTP client connection reuse** (maturity finding #18): each request opens a new connection.
- **Remove the dispatcher debug print.** Every request prints `raw_path:/path:/method:` to stdout (route dispatcher, around `src/compiler/parser/mod.rs:880`).
- **`store` user metadata.** v1 keeps content type, size and CRC32C only (`COMPONENTS_CAPABILITY_MAP.md`).
- **Lock check for panic unwinding.** Optional script from `SPEC-panic-unwinding.md`: confirm no runtime lock is held across a call into generated code.

## Testing

- **Parallelize tests.** `./llm-test` runs self-hosted programs, negative/valgrind checks, integration suites (`tests/integration/run_integration.sh`), and sanitizer builds sequentially. Run independent compile/run items and integration suites concurrently (with isolated output/temp paths and ephemeral ports) to cut local and CI runtime.
- **Long soak tests.** The longest leak test runs 200 to 300 rounds and the HTTP soak 30,000 requests; nothing runs for hours.
- **Default CPU baseline.** Consider making `--cpu x86-64-v2` the default for `llm-clang` so a binary built on an AVX-512 workstation runs on any server.

## Out of scope for now

- SMTP and IMAP clients.
- OpenAPI 3.1 support.
