# TODO

Items discussed and agreed or proposed, not yet built. Ordered by priority within each section; each line names where the detail lives. Finished work goes in `CHANGELOG.md`, not here.

## Tracked Enhancements (GitHub Issues)

- **Key/value & document datastore components (Redis/Valkey, MongoDB):** GitHub issue #28.
- **Automatic vector/matrix compute hoisting (CPU SIMD, CUDA, Vulkan):** GitHub issue #27.
- **Compiler stack frame reduction via `CompileError` and large enum variant boxing (`Expr`, `Token`, `HirRvalue`):** GitHub issue #33.

*(Resolved pre-1.0 items moved to `CHANGELOG.md` / commit history: per-expression source spans & zero-panic diagnostics, OpenSSL 3 `lib/tls` & `lib/crypto` migration + mbedtls removal (#26), empty-preserving `sp`, bounded worker-pool drain & service carrier shutdown, standardized error signaling, `.llmi` 1.0 ABI validation, manifest-driven component discovery (#31), `str`/`bytes` value equality & `I str` folding (#32), `R`/`match` & exact-word keywords (#29), actionable `CompileError` explanations (#30), aarch64 BTI/PAC markings, HTTP/1.1 client keep-alive pool bounds & reuse test, unwind lock/ABI checker, sustained HTTP+SQLite+panic soak harness, OS-thread-local 64-entry LRU regex cache + `REG_NOSUB` + exact router `=` matching, per-task FP control state parity on aarch64 (`FPCR`) and riscv64 (`fcsr`), 3P dynamic DB driver loading (`LlmDriverV1`), `E030` recursion depth guards & deterministic fuzz/property suites, `llmlang test` fingerprint build cache, `// SAFETY:` audit, multi-hour soak profiles & release runbook (`docs/design/release-and-soak.md`), and the 1.0 `STABILITY.md` contract.)*

## Runtime and platform

- **`store` user metadata.** v1 keeps content type, size and CRC32C only (`docs/design/architecture.md`).

## Future / Exploratory

- **Intent & contract metadata nodes:** Unified `M` contract annotations checked statically against pre/post-conditions while compiling away cleanly.
- **BDD/TDD scenario nodes:** Higher-level Given/Expect blocks layered atop colocated `M "test"` unit tests.

## Out of scope for now

- SMTP and IMAP clients.
- OpenAPI 3.1 support.
