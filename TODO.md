# TODO

Items discussed and agreed or proposed, not yet built. Ordered by priority within each section; each line names where the detail lives. Finished work goes in `CHANGELOG.md`, not here.

## Tracked Enhancements (GitHub Issues)

- **Key/value & document datastore components (Redis/Valkey, MongoDB):** GitHub issue #28.
- **Automatic vector/matrix compute hoisting (CPU SIMD, CUDA, Vulkan):** GitHub issue #27.

*(Resolved pre-1.0 items moved to `CHANGELOG.md` / commit history: per-expression source spans & zero-panic diagnostics, OpenSSL 3 `lib/tls` & `lib/crypto` migration + mbedtls removal (#26), empty-preserving `sp`, bounded worker-pool drain & service carrier shutdown, standardized error signaling, `.llmi` 1.0 ABI validation, and removal of dead C stubs and the broken OpenCL prototype.)*

## Runtime and platform

- **aarch64 BTI/PAC markings** in `ctx_aarch64.S` (`bti c` landing pads and the GNU property note), or hardened builds with `-mbranch-protection` silently lose BTI for the whole binary.
- **Per-task floating-point control state on aarch64 and riscv64.** Only x86-64 saves it per task today (MXCSR, x87 control word); on the others a task that changes the rounding mode changes it for every task on that carrier. Nothing in llmlang changes it today.
- **HTTP client connection reuse** (maturity finding #18): each request opens a new connection.
- **`store` user metadata.** v1 keeps content type, size and CRC32C only (`COMPONENTS_CAPABILITY_MAP.md`).
- **Lock check for panic unwinding.** Optional script from `SPEC-panic-unwinding.md`: confirm no runtime lock is held across a call into generated code.

## Testing

- **Long soak tests.** The longest leak test runs 200 to 300 rounds and the HTTP soak 30,000 requests; nothing runs for hours.

## Out of scope for now

- SMTP and IMAP clients.
- OpenAPI 3.1 support.
