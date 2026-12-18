# TODO

Items discussed and agreed or proposed, not yet built. Ordered by priority within each section; each line names where the detail lives. Finished work goes in `CHANGELOG.md`, not here.

## Decisions needed first

- **`sp` and empty fields.** It skips empty fields, which path routing depends on. If CSV semantics are wanted, add a separate operator instead of changing `sp`.
- **Thread-pool shutdown** (maturity finding #37, remainder). Decide what happens to queued work at exit: drain, cancel, or abandon.

## Memory model

- **Finish requiring typed parameters.** `handle`, declared/inferred return types, `.llmi` `-> type` propagation, stdlib annotations (`lib/jwt.llm`, `lib/otel.llm`, component `.llmi`s), and `W002` warnings on untyped parameters are in place. Next: annotate the remaining ~200 untyped test functions until `W002` count is 0, then promote `W002` to a compile error before 1.0.

## Rust-first runtime

New runtime code is Rust unless a C dependency forces otherwise. Core runtime and component ports are complete (`bytes`, `join`, `spool`, `store`, `sqlite`, `fetch`, `pg`, `duckdb`, `json`, `db`, `memory`, `http`, `tasks` in `lib/llm-components`). Remaining C to delete or replace later:

- The OpenCL loader (until the GPU component replaces it) and the unused Redis and Mongo stub drivers.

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

## Out of scope for now

- SMTP and IMAP clients.
- OpenAPI 3.1 support.
