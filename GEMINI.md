# llmlang Project Instructions

This project is a compiler for `llmlang`, a programming language optimized for LLM creation and maintenance.

## Core Mandates
- **Language:** Rust
- **Backend:** LLVM (via `inkwell`)
- **Philosophy:** Performance, Token Efficiency, and Structural Predictability.
- **Design:** See [docs/design/architecture.md](./docs/design/architecture.md) and the plain-text model spec [LLM_SPEC.txt](./LLM_SPEC.txt) (optional parts in `docs/spec/{http,databases,concurrency}.txt`; human-formatted Markdown in [LLM_SPEC.md](./LLM_SPEC.md); runtime internals in [docs/runtime-internals.md](./docs/runtime-internals.md)).
- **Versioning:** No version bumps (Cargo.toml, README, tags) without explicit HITL approval. Always commit and push the version bump (`Cargo.toml`, `Cargo.lock`, `README.md`, `CHANGELOG.md`) to `main` and confirm the push succeeds before creating or pushing the release tag (`vX.Y.Z`)—never push `main` and the tag in the same command—otherwise release details get out of sync.
- **Dependencies:** If you add an external dependency, ensure it is added to the CI runner configuration (e.g. `.github/workflows/ci.yml` and `.github/workflows/release.yml`).

## Workflow
- **Parsing:** Use a hand-written recursive descent parser or `pest` for the prefix-arity AST.
- **IR Generation:** Map the SoA (Struct of Arrays) data layout directly to LLVM IR for SIMD optimization.
- **Testing:** Every new operation or language feature must have a corresponding test case in `tests/`. Prefer self-hosted tests (in `tests/lang/*.llm`) over Rust-based IR tests where practical to ensure continuous dogfooding of the parser and code generator.
- **Doc/Rev-Bump Fast Path:** If the only changes since the last passing build and test cycle are documentation changes or a version/revision bump, no new build/test cycle is necessary.
- **Maintenance Mandates:**
  - **Comments:** Do NOT change comments unless the underlying functionality being described has changed.
  - **Non-Functional Changes:** Avoid spurious changes that affect only formatting or other non-functional aspects of the code. Maintain a high signal-to-noise ratio in all updates.

## LLM Optimization
- Avoid verbose keywords.
- Use De Bruijn indices for scope.
- Enforce linear typing (move/consume).
