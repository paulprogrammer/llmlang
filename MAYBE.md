# Potential Future Enhancements

## Decoupling Compilation from OS Thread Stack
If real-world usage produces Abstract Syntax Trees (ASTs) that are deep enough to exceed the OS thread stack limit (typically 8MB on modern systems), the recursive code generation and parser will currently crash with a stack overflow.

**Proposed Solution:**
Convert the parser and code generation phases from relying on OS call-stack recursion to a heap-allocated trampoline (tail-call elimination) or an iterative stack machine. This ensures the compiler can theoretically process ASTs of unlimited depth, constrained only by available system RAM rather than fixed OS thread boundaries.

## ~~First-Class AST Manipulation API (Semantic Patching)~~ ✅ Implemented
**Status:** Shipped via `llm-mcp`'s `patch_symbol` tool (see [MCP_GUIDE.md](./MCP_GUIDE.md)). Span-splices `.llm` definitions cleanly via `new_source` / `new_body_llm` / `create: true` (plus legacy `new_body_ast`), pre-validating before writing and preserving surrounding comments.

## Intent & Contract Metadata Nodes
Currently, comments are ignored by the compiler, leaving a disconnect between the PO's plain English requirements and the compiled binary. Furthermore, LLM hallucinations can sometimes violate intended business rules if they stray from these unenforced constraints.
**Proposed Solution:**
Introduce unified "Intent Nodes" into the AST that capture both the natural language objective and formal pre/post-condition contracts. These nodes are stripped during LLVM IR generation (costing zero runtime overhead) but serve as a living requirements document. The PO defines the intent and invariants, allowing an LLM to statically verify that its implementation matches both the human description and the mathematical contract. The compiler can extract these nodes to automatically generate living documentation and track implementation progress.

## Deterministic, Explicit State Management
Hidden state mutations and race conditions are notoriously difficult for LLMs to debug, often leading to endless hallucination loops.
**Proposed Solution:**
Double down on linear typing (move/consume semantics) and strict immutability defaults. By forcing all state transitions to be explicit and deterministically verifiable, the LLM is guided into writing robust code that eliminates whole classes of "heisenbugs."

## Native Test-Driven Scenario Nodes (BDD/TDD) *(Partially Implemented)*
**Current status:** Colocated `M "test"` unit test functions, `llmlang test`, and `llm-mcp`'s `run_symbol_tests` tool (mapping failures to AST fingerprints) are shipped (see [USER_GUIDE.md §7](./USER_GUIDE.md#7-testing)). Higher-level Given/Expect scenario contracts remain a future enhancement.

## ~~Built-in Traceability & Telemetry~~ ✅ Implemented
**Status:** Shipped. See [DESIGN.md §8](./DESIGN.md) and [USER_GUIDE.md §9](./USER_GUIDE.md).

Auto-instrumentation via `M "otel" "span_name"` metadata marker. Compiler injects span entry/exit, timing, and trace context propagation. All telemetry serialized through an async MPSC queue. Runtime-configurable output (stdout or HTTP) via `OTEL_EXPORTER_OTLP_ENDPOINT`. Standard library `lib/otel.llm` provides `OtelLog` shape and `emit_span` for manual telemetry.
