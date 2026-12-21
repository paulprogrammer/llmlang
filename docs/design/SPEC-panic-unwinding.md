# Spec: panic unwinding

Status: built (phases 1 to 4), December 16, 2026. Assumptions in section 9
confirmed. Results and remaining limits in section 10.

## 1. Problem

A panic (`! msg`) does not unwind. `llm_panic` records the message and
`longjmp`s to the nearest trap (`^`) or to the task's root, which ends the
task. Every frame in between is discarded without running any release code,
so each value those frames owned leaks.

Measured under LeakSanitizer (`tests/integration/http/orders_api.llm`,
`GET /panic`):

| Release | Leak per panicking request |
|---|---|
| before `fc5718a` | about 420 bytes: request, head, tokens, dispatcher strings |
| after `fc5718a` (panic hook releases the request) | 66 bytes in 3 allocations: two `llm_rt_strdup` (method, path) and one `llm_split` (path segments), all owned by the generated route dispatcher |

Plus whatever the handler itself owns at the moment it panics. A service
whose handlers panic on bad input loses memory in proportion to bad
requests, and the panic test needs LeakSanitizer switched off for its own
server process (`PanicTests` in `tests/integration/test_http_server.py`).

There is a second hazard worse than the leak: a C runtime frame that holds
a mutex while calling generated code would keep it locked forever after a
panic. No such frame exists today (section 5), but nothing prevents one.

## 2. Where the leaked memory lives

The working assumption going in was that only C code needs unwinding,
because Rust frees through `Drop`. The Rust half holds; the C half is
incomplete:

- **Generated code (the compiler's output).** All three allocations above
  are owned by compiled llmlang frames (`__rt_dispatch_1` and the handler),
  and so is every handler local. This is most of the problem, and it is a
  compiler change.
- **C runtime frames that call generated code.** Five sites:
  `connection_task` (`s->dispatch`, http_server.c), `task_trampoline` (the
  task body, tasks.c), `llm_try` (trap body and fallback, io.c), the
  thread-pool worker (`work.fn`, threads.c), and `opencl_dispatch.c`. Of
  these, only `connection_task` owns heap memory across the call today
  (the request, handled by the panic hook since `fc5718a`).
- **Rust components.** They never call back into generated code (jose,
  multipart, store, store_gcs call only into the C runtime, for example
  `llm_fetch`), so no Rust frame ever sits between a panic and its trap,
  and Rust's own panics are caught at every export (`llm-rt-sys`,
  `catch_unwind`). Nothing to change; one invariant to keep (section 6).

## 3. Design (recommended): forced unwinding with cleanup pads

This is the mechanism glibc uses for `pthread_cancel`, applied to panics:

1. **Raising.** `llm_panic` allocates an `_Unwind_Exception` and calls
   `_Unwind_ForcedUnwind(exc, stop_fn, NULL)` instead of `longjmp`.
2. **Cleanup in generated code.** Functions get the `uwtable` attribute and
   the personality `__gcc_personality_v0` (cleanup-only, ships in libgcc and
   compiler-rt; no custom personality to write). A call that can panic,
   made while the frame owns something, becomes `invoke`; its unwind edge is
   a landing pad that releases what the frame owns at that point (owned
   locals plus pending temporaries, section 4), then `resume`s.
3. **Cleanup in C.** The runtime compiles with `-fexceptions`. The five
   callback sites release what they own through
   `__attribute__((cleanup(fn)))`, which runs during forced unwinding.
   `connection_panic_hook`'s manual request release goes away.
4. **Stopping.** `stop_fn` is called for each frame on the way up. `llm_try`
   records its frame's canonical frame address (CFA) in the trap frame;
   when the unwind reaches that frame, `stop_fn` `longjmp`s into it (as
   today), after every inner frame's cleanups have run. At the end of a
   task's stack (`_UA_END_OF_STACK`), or at the task root's recorded CFA,
   it hands over to the root handler, which runs the panic hook and ends
   the task as now.
5. **No trap, main thread.** Unchanged: print the message, `exit(1)`. The
   process is ending; unwinding first would only delay it.

### Alternatives considered

| Option | For | Against |
|---|---|---|
| **A. Forced unwind + cleanup pads (recommended)** | No cost when nothing panics; exact release; canonical mechanism (pthread cancellation, C++ exceptions); covers C and generated code with one scheme | Unwind tables (binary size, estimate +5 to 10 %, to be measured); `invoke` limits some optimizations around calls; the custom coroutine switch needs correct CFI |
| B. Shadow stack of owned pointers per task | Portable, no unwinder involved | Every allocation and release pays a push and pop on the hot path; ownership moves (`>`) must update it; easy to get subtly wrong |
| C. Per-request memory region freed at request end | Simple for HTTP | Values escape requests (globals, caches, results stored in shapes); breaks reference counting; does nothing for traps outside HTTP |
| D. Status quo plus documentation | Free | 66+ bytes per panic forever; the LeakSanitizer exception stays |

B is the fallback if the spike (section 8, phase 1) shows the unwinder
cannot walk task stacks reliably on all three platforms.

## 4. Compiler work

- **What a landing pad releases.** At each `invoke` site: every local whose
  state is `Available` or `Borrowed`-but-owned (the same set the epilogue
  drops today), plus pending temporaries: owned values already produced by
  an expression that has not yet consumed them (in `sc $ a @1 f $ b`, the
  result of an earlier argument while `f` runs). The codegen does not track
  pending temporaries today; that tracking is the bulk of the work and the
  main risk of double releases. Parameters follow the existing rule: a
  parameter the callee releases at its epilogue is also released by its
  landing pad.
- **Which calls become `invoke`.** Calls to user functions, `llm_try`, and
  runtime functions that can reach generated code or `llm_panic`. All
  other runtime functions are declared `nounwind` (an allowlist kept next
  to the runtime's declarations). A call made while the frame owns nothing
  stays a plain `call`.
- **Pads are shared** between `invoke` sites with identical release sets,
  to limit code growth.
- **Trap sub-functions** (`trap_try_N`, `trap_fallback_N`) follow the same
  rules; captures are borrowed, so they are not released by the pads.
- **Instances (SoA shapes) and `G` values** are released exactly as the
  epilogue releases them now; no new ownership rules.

## 5. Runtime work

- `llm_panic`: forced unwind instead of `longjmp`; the message stays
  per task (`llm_panic_msg`).
- `llm_try`: records its CFA; its `setjmp` stays as the landing point
  `stop_fn` jumps to.
- `llm_ctx_swap` and `task_trampoline`: CFI that terminates the unwind at
  the task's base (`.cfi_undefined rip` on x86-64, `lr` on aarch64), so the
  unwinder stops at the task root instead of walking into the scheduler's
  stack. The ASan fiber annotations added in `aa40c92` stay.
- `connection_task`: releases the in-flight request with a cleanup
  attribute; `connection_panic_hook` keeps only the 500 reply and the
  connection bookkeeping.
- **Work items run by a joiner.** `llm_join` helps by running queued work
  (`llm_do_work`) on the joining thread's stack. If that item panics while
  the joiner sits inside a trap, today's `longjmp` skips `llm_complete`,
  and anything else waiting on that handle waits forever. With unwinding,
  `llm_do_work` completes the handle (result 0, panic recorded) in a
  cleanup before the unwind continues. Fixing this does not depend on the
  rest of the design; it could ship on its own.
- **Locks.** None of the 37 `pthread_mutex_lock` sites holds a lock across
  a call into generated code today. Add a check to `llm-test` (a short
  script over the five callback sites) so it stays that way.

## 6. Invariant: no Rust frame between a panic and its trap

Forced unwinding through a Rust frame not declared `extern "C-unwind"` is
undefined behavior. Today it cannot happen, because Rust components never
call generated code. If a component ever needs to (a callback API, an
iterator over user functions), its entry points must be `extern
"C-unwind"` and catch nothing, so the forced unwind passes through with
`Drop` running. Recorded in `docs/components.md` and `docs/design/architecture.md`.
runtime rule.

## 7. Testing

All under LeakSanitizer in the sanitizer stage, and the program-level ones
also under valgrind (x86-64-v2):

**Positive**
- A handler panicking with owned locals and three nested user frames, each
  owning strings and a `jp` result: 0 bytes leaked after 1,000 panics.
- A panic while an expression has pending temporaries (`sc` with a
  panicking second argument).
- A trap inside a loop, panicking every iteration for 10,000 iterations:
  heap flat, the fallback value correct each time.
- Nested traps: a panic in an inner fallback lands in the outer trap.
- A panic inside a task that has parked (fetch, then panic): the task ends,
  others keep running, nothing leaks.
- The HTTP `PanicTests` server runs with LeakSanitizer on: the
  `detect_leaks=0` exception in `test_http_server.py` is removed. This is
  the acceptance test for the whole change.
- A soak: 50,000 panicking requests; resident memory at the end within 5 %
  of resident memory after the first 1,000.

**Negative**
- A panic with no trap on the main thread still prints the message and
  exits 1.
- A panic in a thread-pool worker without a trap still exits 1 (unchanged
  behavior, now tested).
- A binary built without unwind tables (simulated by stripping
  `.eh_frame`) fails loudly at the first panic instead of corrupting
  memory: `_Unwind_ForcedUnwind` returns `_URC_END_OF_STACK` immediately
  and `llm_panic` falls back to the current `longjmp` with a warning.

**Cost checks**
- Binary size of every test program before and after; the change lands
  only if the median growth is under 15 %.
- `simd_perf_test` and the http_server suite's timing: no regression beyond
  run-to-run noise when nothing panics.

## 8. Phases

1. **Spike, go/no-go (small).** Forced unwind from `llm_panic` through one
   hand-written IR function with a cleanup pad, on a task stack switched by
   `llm_ctx_swap`, stopping at an `llm_try`. Run on x86-64 Linux, aarch64
   Linux (cross-built, run under qemu-user) and macOS (CI). If any platform
   cannot unwind task stacks, stop and re-plan around option B.
2. **Runtime (small).** `llm_panic`, `llm_try`, `stop_fn`, task root, CFI,
   `-fexceptions`, `connection_task` cleanup.
3. **Compiler (large).** `uwtable`, personality, `invoke` with shared
   pads, the `nounwind` allowlist, pending-temporary tracking.
4. **Tests and acceptance (medium).** Section 7; remove the LeakSanitizer
   exception; update `LLM_SPEC.md` section 7 ("Panics do not unwind"
   becomes "Panics release what the skipped frames owned").

## 9. Assumptions to review

1. Unwinding only on the way to a trap or a task root. A panic that ends the
   process does not unwind first.
2. Panics stay rare: a few unwind-table megabytes and some lost
   optimization around calls are acceptable; zero cost when nothing panics
   matters more than panic speed (a forced unwind costs microseconds per
   frame; `longjmp` costs nanoseconds).
3. macOS and aarch64 Linux remain supported targets, so the spike must pass
   on both before phase 2.
4. Thread-pool work (`threads.c`) keeps "panic without a trap ends the
   process". Making it end only the work item is a separate decision.
5. OpenCL dispatch is out of scope: the kernel runs on the device and
   cannot reach `llm_panic`.

## 10. Results

**Spike (phase 1).** `tests/runtime/panic_unwind_test.c` passes on x86-64
glibc (Fedora 44), on aarch64 and riscv64 musl (Alpine 3.21 under
qemu-user, `tests/runtime/run_cross_arch.sh`), and under ASan,
LeakSanitizer and UBSan. Each task already has a trap frame at its root, so
every unwind stops at a trap; past that, each task stack now ends in
`llm_task_entry`, whose CFI marks the outermost frame, so a walk that does
reach the bottom ends cleanly. macOS is exercised only by CI.

riscv64 found one bug: the trap anchor was the owner's frame address, and
on RISC-V the frame pointer is the CFA itself, so the walk went one frame
past the trap owner and crashed on nested traps. The anchor is now the
trap frame's own address (a local of the owner), which lies strictly below
the owner's CFA on every architecture.

**Runtime (phase 2).** `llm_panic` calls `_Unwind_ForcedUnwind`; a trap
frame records its owner's frame address (`anchor`), and the stop function
jumps into the trap once the next frame to unwind is the owner's own. The
runtime and C components build with `-fexceptions -funwind-tables`. The
HTTP panic hook keeps only the connection's own reference to the request.
The joiner hazard is fixed: `llm_do_work` completes a panicking item's
handle (result 0) in a cleanup.

**Compiler (phase 3).** Every generated function has unwind tables
(`uwtable`). A call that can reach a panic (user functions, `map` and
`flt` callbacks, `llm_try`, `llm_join`, `llm_panic` itself) becomes an
`invoke` when the frame owns something at that point; its cleanup block
releases owned locals and parameters, held temporaries, and owned
arguments the callee only borrows, then resumes. Temporaries are held by
the call arguments, `sc`, `map`, `flt`, `G`, `S` and every other operator
with several operands (16 arms, transformed mechanically). Trap bodies and
parallel tasks start with no held temporaries: they are separate
functions.

**Tests (phase 4).**
- `tests/runtime/panic_unwind_test.c`, 29 checks: cleanups in every
  skipped frame, no double release without a panic, nested traps, 10,000
  panics, a frame without unwind information (trap still reached, cleanups
  below the gap still run), 200 tasks panicking after parking, a panic in
  a work item run by a joiner, a panic with no trap exiting 1. Negative
  controls: built without `-fexceptions` it fails 6 of 6 cleanup tests;
  with the joiner cleanup removed, joining the panicked item hangs.
- `tests/lang/leak/panic_unwind.llm`, 11 ownership paths, 300 rounds,
  under valgrind and LeakSanitizer: 0 bytes in use at exit. Built by the
  previous compiler and runtime: 119,864 bytes definitely lost in 4,199
  blocks, 14 valgrind errors.
- HTTP: the panic test runs with LeakSanitizer (its `detect_leaks=0`
  exception is gone), and a soak keeps resident memory within 3 % across
  20,000 panicking requests after warm-up (measured: 14,324 kB before and
  after; the previous runtime leaked about 66 bytes per panic, +9 %).

**Cost.** Linked test binaries grow 0 to 4.4 % (median 0.5 %); the
runtime's objects grow 0.5 %. Generated objects alone grow a median 17 %
(`.text` 8 %), almost all unwind tables, which matters only relative to
the few kilobytes of generated code in each test program. Nothing changes
at run time when no panic happens beyond `invoke` in place of `call`; the
http_server suite's timing is unchanged (7.6 s sanitized before and after).

**Remaining limits.**
- Values held only in registers by hand-written C between two runtime calls
  are not tracked; no such path exists today (the runtime never calls
  generated code while owning anything but the HTTP request).
- A frame without unwind information ends the walk at that frame: the trap
  is still reached, but frames between the gap and the trap are not
  cleaned. All generated code, the runtime and C components have tables;
  third-party C libraries never call back into llmlang code.
- Rust components must keep never calling generated code (section 6).

**v0.8.0 updates:**
- `opencl_dispatch.c` was removed (`8c15219`).
- Core callback frames (`connection_task`, `http_guard_deny`, `task_run_body`) were migrated to Rust (`lib/http`, `lib/tasks`) using `extern "C-unwind"` with no held locks or `Drop` locals across generated-code calls.
- The lock and `C-unwind` verification script (`tests/runtime/check_unwind_locks.sh`) is implemented and wired into `llm-test`.
