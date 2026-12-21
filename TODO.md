# TODO

Items discussed and agreed or proposed, not yet built. Ordered by priority within each section; each line names where the detail lives. Finished work goes in `CHANGELOG.md`, not here.

## Tracked Enhancements (GitHub Issues)

- **Key/value & document datastore components (Redis/Valkey, MongoDB):** GitHub issue #28.
- **Automatic vector/matrix compute hoisting (CPU SIMD, CUDA, Vulkan):** GitHub issue #27.

*(Resolved pre-1.0 items moved to `CHANGELOG.md` / commit history: per-expression source spans & zero-panic diagnostics, OpenSSL 3 `lib/tls` & `lib/crypto` migration + mbedtls removal (#26), empty-preserving `sp`, bounded worker-pool drain & service carrier shutdown, standardized error signaling, `.llmi` 1.0 ABI validation, manifest-driven component discovery (#31), `str`/`bytes` value equality & `I str` folding (#32), `R`/`match` & exact-word keywords (#29), actionable `CompileError` explanations (#30), aarch64 BTI/PAC markings, HTTP/1.1 client keep-alive pool bounds & reuse test, unwind lock/ABI checker, sustained HTTP+SQLite+panic soak harness, and removal of dead C stubs and the broken OpenCL prototype.)*

## Runtime and platform

- **Per-task floating-point control state on aarch64 and riscv64.** Only x86-64 saves it per task today (MXCSR, x87 control word); on the others a task that changes the rounding mode changes it for every task on that carrier. Nothing in llmlang changes it today.
- **`store` user metadata.** v1 keeps content type, size and CRC32C only (`COMPONENTS_CAPABILITY_MAP.md`).

## Out of scope for now

- SMTP and IMAP clients.
- OpenAPI 3.1 support.
