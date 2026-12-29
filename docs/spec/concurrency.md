# llmlang Spec: Structured Concurrency and Channels
[OPTIONAL PART — Core spec: `LLM_SPEC.md`]

Load this part when using `par`, `fan`, `pmap`, typed bounded channels (`chan`/`csend`/`crecv`/`cclose`), or `M "max_fork_depth"`.

## 1. Structured Concurrency Operators
* `par` : Bounded Fixed Fan-Out/Fan-In. `par limit N [name expr]... join_body` evaluates `N` (`1..=64`) heterogeneous branch expressions concurrently bounded to `limit` workers (`1..=1024`), captures outer bindings into a heap refcounted frame, binds each branch result in order as `name_0..name_{N-1}` for `join_body`, and drops any unconsumed owned results at scope exit. On sibling panic, cancels enclosing channel waits (`499`), drains all siblings, drops completed sibling results, and re-raises on the joiner.
* `fan` : Bounded Dynamic Fan-Out / Ordered Reduction. `fan limit count idx task_body acc val init reduce_body` runs `0..count` (`count >= 0`) concurrent task instances bounded to `limit` (`1..=1024`), collecting results and sequentially reducing `0..count` in deterministic order (`reduce_body` owns `acc` and `val` with `idx` bound as `^2`, and may mutate an `acc` Shape returned to the next step).
* `pmap` : Bounded Parallel SoA Map. `pmap limit inst "field" func` transforms column `"field"` in parallel across up to `limit` (`1..=1024`) workers using a 1-arg function `func` matching the column's declared `FieldType` (`E024`), copying untouched columns into a new owned SoA instance.

## 2. Typed Bounded Channels (`chan:<T>`)
* `chan Type cap` creates a refcounted bounded FIFO channel (`1 <= cap <= 1048576`, element type `int`/`money`/`f64`/`bool`/`str`/`bytes`/`json`/`handle`/`<Shape>`, never nested `chan:chan:...`). `sl ch` returns the buffered item count.
* `csend ch val` and `csend_to ch val ms` transfer ownership of refcounted values into the buffer (`1` on success, `0` with `err code`: `408` timeout, `410` closed, `499` scope cancelled).
* `crecv ch` and `crecv_to ch ms` dequeue and return an owned element (draining buffered items after `cclose` until empty -> `410`).
* `cclose ch` closes the channel and wakes all waiters (`1` first close, `0` if already closed).
* Blocking channel ops park coroutine carriers without pinning OS threads.

## 3. Capture, Mutation, and Loop-Fork Safety
* **No moves of captures (`E016`):** You cannot move (`>`) a variable captured from a parent scope inside a `par` branch, `fan` task/reducer, or `^` trap.
* **No early return in tasks (`E029`):** `R` is disallowed inside `par` branches and `fan` task/reducer bodies (allowed in `par` join bodies).
* **Captured shapes are read-only (`E032`):** Inside `par` branches and `fan` tasks, mutating a captured outer Shape with `S` or `A` (directly, via an alias, or via a mutating helper) fails at compile time with `E032`.
* **Loop-fork guard (`E031`):** `M "max_fork_depth" N : fn ...` (`1 <= N <= 16`) explicitly opts a recursive function into bounded divide-and-conquer forking; unannotated call-graph cycles crossing `par`/`fan`/`pmap` fail with `E031`. Once `fork_depth >= max_depth` (runtime default `LLM_MAX_FORK_DEPTH=8`), nested scopes execute sequentially on the caller thread.
