# llmlang User Guide

`llmlang` is a token-optimized programming language designed for LLMs. This guide explains how to use the compiler output to create executable binaries.

## 1. Unified Clang Workflow

`llmlang` provides a wrapper script `llm-clang` that integrates directly with the Clang driver. This allows you to compile and link `.llm` files as if they were `.c` files.

### One-Command Build

```bash
./llm-clang my_program.llm -o my_program
./my_program
```

### End-to-End Example

```bash
# 1. Create source
echo ": main + 40 2" > test.llm

# 2. Build to binary
./llm-clang test.llm -o test_bin

# 3. Run
./test_bin
echo $?
# Output: 42
```

## 2. Compiler Configuration

`llmlang` supports external configuration via command-line flags or a JSON configuration file.

### CLI Options

| Flag | Description | Default |
| :--- | :--- | :--- |
| `-o <path>` | Set output binary/object path. | `a.out` |
| `-S, --emit-ir` | Emit LLVM IR instead of an object/binary. | `false` |
| `--emit-sig` | Emit a `.llmi` interface file alongside compilation. | `false` |
| `-I <path>` | Add a directory to the module and component search path (repeatable). | none |
| `-c, --config <file>` | Load a JSON config file. | `None` |
| `--parallel <n>` | Complexity threshold for auto-parallelism. | `50` |
| `--threads <n>` | Number of worker threads in the pool. | `8` |
| `--queue <n>` | Work-stealing queue size. | `64` |
| `--target <triple>` | Emit the object for another 64-bit target, e.g. `aarch64-unknown-linux-gnu` (`llmlang` only; `llm-clang` links for the host). | host |
| `--cpu <name>` | CPU to generate code for: `x86-64-v3` (default on x86_64), `generic` (default on aarch64/riscv64), `native` (the build machine), or an LLVM CPU name such as `x86-64-v2` or `neoverse-n1`. Also read from `LLM_CPU`; `llm-clang` passes it through. | `x86-64-v3` on x86_64, `generic` elsewhere |
| `--sanitize` | Instrument generated code with AddressSanitizer (`llm-clang` also builds C runtime/components with ASan + UBSan; equivalent to `LLM_SANITIZE=1`). | `false` |
| `--debug-router` | Emit `raw_path:` / `path:` / `method:` stdout trace lines in generated `rt` HTTP router dispatchers (also enabled by `LLM_DEBUG_ROUTER=1`; `llm-clang` passes it through). | `false` |

**Choosing a CPU.** By default, x86_64 builds target the `x86-64-v3` datacenter baseline (AVX, AVX2, FMA, BMI1/2 — standard on RHEL 10, AWS/GCP/Azure modern fleets, and GitHub Actions runners) so SoA columnar loops get 256-bit AVX2 vectorization without emitting AVX-512 instructions that crash with SIGILL on servers without AVX-512. Builds for aarch64 and riscv64 default to `generic`. Pass `--cpu native` on a host build to tune exclusively for the build machine, or `--cpu x86-64-v2` for pre-Haswell (2009–2013) x86_64 hardware. `--cpu native` with `--target` is E021.

**Sanitizer builds.** `LLM_SANITIZE=1 ./llm-clang prog.llm -o prog` (or `llm-clang --sanitize`) instruments the generated code with AddressSanitizer and builds the C runtime shims and C components with AddressSanitizer and UndefinedBehaviorSanitizer; LeakSanitizer reports unreleased memory at exit. Unlike valgrind (which requires `--cpu x86-64-v2` on AVX-512 machines), sanitizer builds check the default `x86-64-v3` (or `--cpu native`) code directly. Instrumented objects live apart from normal ones (`target/runtime-san`, `target/components-san`); the Rust runtime/component staticlib links uninstrumented (with allocations still routed through ASan's allocator). AddressSanitizer's documented typical cost is about 2x the run time and 3x the memory. Run with `ASAN_OPTIONS=detect_leaks=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1` (LeakSanitizer is Linux-only; leave `detect_leaks` out on macOS). `llm-test` runs every program, leak test and integration suite this way as its last stage (`LLM_TEST_SANITIZE=0` skips it; it also skips itself when clang cannot link the sanitizer runtimes).

**Code generation backends.** LLVM is linked into `llmlang` statically, and each backend adds its whole code generator to the binary, so backends are Cargo features: `target-x86` and `target-aarch64` by default, `target-riscv` on request (`cargo build --release --features target-riscv`). `llmlang --version` lists the backends a build contains; asking for a target whose backend is missing fails with E021 and names the feature to enable. Only 64-bit targets are accepted (the runtime assumes 64-bit integers and pointers); WebAssembly is not offered because the runtime needs threads and sockets.

**Runtime architectures.** The runtime switches between tasks with a few dozen lines of assembly per architecture (`src/runtime/ctx_x86_64.S`, `ctx_aarch64.S`, `ctx_riscv64.S`), so all three backends produce programs that run. Each fresh task starts in `llm_task_entry`, which marks the bottom of the task's stack for debuggers and unwinders. On any other architecture the runtime falls back to `ucontext` (glibc or macOS only; musl is refused at build time because its usual stand-in, libucontext, loses floating-point registers on some architectures). The fallback makes a system call on every switch, about 7 times slower; `LLM_RT_CFLAGS=-DLLM_CTX_PORTABLE ./llm-clang ...` forces it for testing. `tests/runtime/run_cross_arch.sh` runs the runtime's task and panic tests on aarch64 and riscv64 under qemu.

| Backends | `llmlang` size (stripped, LLVM 22) |
|---|---|
| all 20 LLVM backends (previous build) | 121.3 MB |
| x86 + aarch64 (default) | 54.7 MB |
| x86 + aarch64 + riscv | 65.8 MB |

Linking a cross-compiled object needs the C runtime and components built for the target with a cross toolchain (`clang --target=<triple> --sysroot=<dir>`); `llm-clang` does not do this.

### Configuration File (`llmlang.json`)

You can also use a JSON file for configuration. Flags provided on the CLI will override values in the file.

```json
{
  "parallel_threshold": 100,
  "max_threads": 4,
  "queue_size": 32
}
```

## 3. Temporal Logic (libtai Baseline)

`llmlang` uses a high-precision temporal model inspired by D.J. Bernstein's `libtai`. It distinguishes between **TAI64 labels** (atomic time) and **Calendar Time**.

*   **Atomic Now (`tn`):** Returns the current TAI64 label as an `i64`.
*   **Get Component (`tg T i`):** Decomposes a label into human-readable parts (0=Y, 1=M, 2=D, 3=H, 4=m, 5=S).
*   **Set Label (`ts Y M D H m S`):** Composes a TAI64 label from calendar parts.

Example:
```llm
: main
    L now tn
    L year tg $ now 0
    ) 1 sc "Current Year: " str > year
```

## 4. Cross-Module Imports (`.llmi`)

`llmlang` supports modular programming via structural signature files with the `.llmi` (LLM Interface) extension.

### The `.llmi` Workflow
When you compile a module with an output path, `llmlang` automatically generates a `.llmi` file. This file contains the signatures of all exported symbols (`X`) and shape definitions.

1.  **Define Library (`math.llm`):**
    ```llm
    X : add x y + $ x $ y
    ```
2.  **Compile Library:**
    ```bash
    ./llm-clang -c math.llm -o math.o
    # Generates math.o and math.llmi
    ```
3.  **Import in Client (`main.llm`):**
    ```llm
    I math add
    : main @2 add 10 20
    ```
4.  **Link and Run:**
    ```bash
    ./llm-clang math.o main.llm -o main
    ./main
    ```

`llm-clang` handles linking multiple `.llm` and `.o` files automatically.

Typed parameters and typed shape fields are written into the `.llmi` file (`: bill_total 2 b:Bill n:int`, `# Bill number:str cents:money`), so the client's calls are checked against them (E024) and strings are handed over the way the library expects. Untyped parameters carry their ownership too: `ref:_` when the library function releases the argument, `ref:&` when it only borrows it, and `owned` marks a returned string the caller must release (`: wire_ref 1 owned ref:&`). Rebuild a library's `.llmi` after upgrading `llmlang`; an interface without these markers makes clients leak or free values the library still uses.

### Typed Parameters and Return Types
Parameters and return values may declare their type with any shape-field type (`int`, `money`, `f64`, `bool`, `str`, `bytes`), `handle` (managed runtime/component handles such as database connections, HTTP requests, JSON handles, stores, or spools), or a shape name:
```llm
# Bill number:str cents:money days_late:int

: late_fee:money b:Bill i:int
    L days G $ b days_late $ i
    ? gt $ days 0
        / * G $ b cents $ i 15 1000
        0
```
* **Ownership:** the type settles ownership directly — `str`, `bytes`, and `handle` belong to the callee (and are auto-dropped on return/unwind unless moved), numbers (`int`, `money`, `f64`, `bool`) are plain values, and shape instances are borrowed.
* **Return types:** `: name:ret_type params...` declares a checked return type (E024 on body mismatch, E006 on unknown shape). When omitted, return types are inferred to a fixpoint from the function body and propagated into `.llmi` files (`-> type`), so function results are known at subsequent call sites.
* **Shape parameters** carry their shape, so field typos are caught (E007) and `jn`, `insert` and `get` work on them.
* **Untyped parameters** emit `W002` warnings during compilation (soft migration path before typed parameters become required for 1.0).

### Money and Floating-Point Conversions
`money` and `f64` are **separate, non-interchangeable types** in `llmlang`:
* **`money`** is a signed 64-bit integer scaled by `10000` (4 fixed decimal places, range roughly ±$922 trillion). Arithmetic with `%+`, `%-`, `%*`, `%/` and formatting with `% str` stay exact in base 10.
* **`f64`** is an IEEE 754 binary64 floating-point value (passed and returned in hardware FP registers across both `llmlang` functions and `@ffi` calls such as `I json get_float`).

Passing an `f64` to a `money` parameter, storing an `f64` in a `money` field, or passing an `f64` to `%+`/`%-`/`%*`/`%/`/`% str` fails at compile time with **E024**. Convert explicitly at the boundary using the built-in `num` FFI module:

| Function (`I num ...`) | Signature | Behavior |
| :--- | :--- | :--- |
| `num money` | `str/bytes -> money` | Exact base-10 string parse (up to 4 decimal places, **no float rounding**). Sets `err code = 400` and returns `0` on invalid input, >4 decimals, or overflow. |
| `num float` | `str/bytes -> f64` | Strict finite decimal/scientific parse (rejects whitespace, hex floats, `NaN`, `Inf` with `err code = 400`, returns `0.0`). |
| `num to_money` | `f64 -> money` | Converts `f64` units to `money` via `llround(x * 10000.0)` (**half away from zero**, e.g. `0.00005` → `0.0001`, `-0.00005` → `-0.0001`). Rejects `NaN`, `±Inf`, and out-of-range values with `err code = 400` and returns `0`. |
| `num to_float` | `money -> f64` | Converts `money` to `f64` (`(double)m / 10000.0`). |

**Best practices for financial code:**
1. **Prefer exact decimal ingestion when available.** Use `%12.50` literals, `I num money` for decimal strings, or typed `ju` (`# Line amount:money`) for JSON payloads so amounts never pass through binary floating-point.
2. **Use `I json get_float` + `I num to_money` when integrating with float APIs** (FX feeds, telemetry, scientific/ML scores, or untyped JSON numbers):
   ```llm
   I json parse
   I json get_float
   I num money
   I num to_money
   I num to_float
   I err code

   : eur_to_usd:money eur:money fx:f64
       @1 to_money * @1 to_float $ eur $ fx

   : main
       L quote @1 parse "{\"eur_usd\":1.0825}"
       L fx @2 get_float $ quote "eur_usd"
       L invoice @1 money "1000.00"
       L usd @2 eur_to_usd $ invoice $ fx
       ? = @0 code 0
           . ) 1 sc "USD " sc %str $ usd "\n"
           0
           1
   ```
3. **Accumulate totals in `money`, not `f64`.** Convert to `f64` only for non-decimal math (FX multiplication, ratios, compound interest) and round back to `money` once via `num to_money`. `f64` represents integers exactly up to ±2⁵³ (~$900 billion at 4 decimals before sub-cent rounding); always check `I err code` after `num to_money` on untrusted float inputs.
4. **Formatting:** use `% str` for `money` (always 4 decimal places, e.g. `"-0.5000"`) and `str` for `int` or `f64` (e.g. `str 1.25` → `"1.25"`).

### Standard Libraries
For common math functions (sin, cos, abs, etc.), see the [llmlang-math](https://github.com/paulprogrammer/llmlang-math) implementation. It serves as a reference for creating and importing portable modules.

## 5. Language Quick Reference

| Operation | Syntax | Description |
| :--- | :--- | :--- |
| **Define** | `: name[:ret] p1:type ... body` | Define a function with optional return and parameter types (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `handle`, `<Shape>`). |
| **Export** | `X ...` | Mark a definition for external consumption. |
| **Apply** | `@<n> func args` | Call a function with `<n>` arguments (defaults to 1). |
| **Branch** | `? cond t f` | Conditional branch (phi-merge). |
| **Move** | `> ^index` | Consume a variable (Linear Ownership). |
| **Borrow** | `$ ^index` | Read a variable without consuming. |
| **De Bruijn** | `^0`, `^1` | Reference variables by scope depth. |
| **Shape** | `# Name f1 f2:money ...` | Define a Struct of Arrays memory layout; fields may be typed. |
| **New** | `N Name count` | Allocate a new SoA instance. |
| **Get** | `G instance f idx`| Load value from SoA column. |
| **Set** | `S instance f idx v`| Store value to SoA column. |
| **Let** | `L name val body` | Create a local binding. |
| **Import** | `I mod symbol` | Import external symbol. |
| **Compare** | `=`, `lt`, `gt` | Compare two values (returns 0 or 1). `<` can also be used for `lt`. |
| **Bitwise** | `&`, `\|`, `xor` | Bitwise AND, OR, XOR. |
| **String** | `"text"` | String literal. |
| **Len** | `sl str` | Get string length. |
| **Concat** | `sc s1 s2` | Concatenate two strings. |
| **Sub** | `ss s start len` | Extract substring. |
| **Loc** | `sf s pat` | Find index of pattern in string. |
| **Regex** | `sr s regex` | Match string against regex. |
| **System** | `( h`, `) h s` | Read/Write to/from file handles. |
| **Stringify**| `str int\|f64` | Convert integer or `f64` to string. |
| **Split** | `sp s d idx` | Field `idx` of `s` split on the literal delimiter `d`; empty fields are skipped. |
| **JSON** | `jp inst`, `ju json "Shape"` | Serialize to/Deserialize from JSON (validated when fields are typed). |
| **Map** | `map inst "f" func` | Map function over SoA column. |
| **Filter** | `flt inst func` | Filter SoA instance by predicate. |
| **Join** | `jn l r "key" "Out"` | In-memory inner equi-join of two SoA instances (`"lkey=rkey"` for differing names). |
| **Money** | `%+`, `%-`, `%*`, `%/` | Exact 4-decimal fixed-point math (rejects raw `f64`). |
| **MoneyStr**| `%str money` | Format `money` value to string (`"-0.5000"`). |
| **Panic** | `! message` | Unwind to nearest trap (or abort task/process) with error message. |
| **Trap**  | `^ try fall` | Catch panic and run fallback (when not a De Bruijn index). |
| **Time**  | `tn`, `tg`, `ts` | TAI64 and Calendar primitives. |
| **TimeNano**| `tns` | High-resolution monotonic time (nanoseconds). |
| **TimeZone**| `tz` | Get local timezone name. |
| **Env** | `env key` | Access system environment variables. |
| **HTTP Client**| `http method url body` | Make an HTTP request (links `fetch`). |
| **HTTP Server**| `srv op arg`, `hdr req name` | Low-level HTTP server operations and request header lookup. |
| **HTTP Router**| `rt port N [m p h]... fb` | Concurrent coroutine HTTP router with `:param` paths (enable trace logging with `--debug-router`). |
| **Metadata** | `M tag val target` | Attach metadata (`"test"`, `"otel"`, `"guard"`, `"deny"`, etc.) to a definition. |
| **OtelEmit** | `oe type a1 a2 a3` | Push telemetry payload to async MPSC queue. |
| **Sequence** | `. e1 e2` | Evaluate e1 then e2, returning e2. |

## 6. Business Logic Example

```llm
# Bill id:int amount:money

: process_tax:money amt:money
    %* $ amt %1.15  // 15% Tax

: main
    L b N Bill 1
    . S $ b id 0 101
    . S $ b amount 0 %1000.00
    L taxed map > b "amount" process_tax
    L total G $ taxed amount 0
    L msg sc "Total with Tax: " %str > total
    . ) 1 > msg
    0
```

## 7. Testing

`llmlang` includes a self-hosted test suite for behavioral verification.

### Running Tests

```bash
# Run all tests (Rust + llmlang)
cargo test && ./llm-test
```

The `./llm-test` script compiles and runs all test programs in `tests/lang/*.llm`. You can also run specific tests:

```bash
./llm-test tests/lang/math.llm
```

Every compile, program run, server script and integration suite runs in parallel across all available CPU cores (`LLM_TEST_JOBS=N` overrides concurrency; `LLM_TEST_JOBS=1` runs serially) under a per-item ceiling so a wedged test fails with `timed out after Ns` instead of stalling the run. Each stage prints its elapsed time as it finishes, and a table of stage times precedes the summary. `LLM_TEST_TIME_SCALE=N` multiplies every ceiling (CI uses 3; `0` disables them), and `LLM_TEST_TIMES=file.tsv` records each item's duration, for recalibrating the ceilings in `llm-test` and `tests/integration/run_integration.sh` after a real change in test cost.

### Native Test Harness (`llmlang test`)

Tests are written next to production code as functions tagged with the `M "test"`
metadata operator — no new keywords. Tagged functions are isolated into a test
execution tree and stripped from the production compilation target.

```llm
: add a b
    + $ a $ b

M "test" "addition works" : test_add_ok
    ? = @2 add 2 3 5
        0
        ! "math broken"
```

A test **passes** if it runs to completion and **fails** if it panics (`!`); the
runner wraps each execution in a trap (`^`) and records the panic message. Each
test runs in a fresh process with a re-initialized environment, so no state
leaks between tests. Inside a trap fallback, the last panic message is
available via `env "LLM_PANIC_MSG"`.

```bash
# Run a file (or a directory, scanned recursively)
llmlang test tests/harness/pass_suite.llm

# External mock data: injected as TEST_DATA_DIR (default ./tests/data)
llmlang test suite.llm --test-data-dir ./mocks

# Machine-readable output
llmlang test suite.llm --format=json
```

Test data is never inlined in the AST — tests load it at runtime with the
existing `fo`/`(` (read) and `ju` (JSON unpack) operators from
`env "TEST_DATA_DIR"`. Exit code is `0` on total success (including "0 tests
found") and `1` on any failure. The same engine backs the `run_symbol_tests`
MCP tool, which maps failures to AST fingerprints for diagnostic loops (see
[MCP_GUIDE.md](./MCP_GUIDE.md)).

The harness's own validation suite lives at `tests/harness/run_harness_tests.sh`.

## 8. Understanding Diagnostics

If the compiler outputs a code like `E005` or `W001`, refer to [DIAGNOSTICS.md](./DIAGNOSTICS.md) for the human-readable mapping. These codes are optimized to save LLM tokens.

## 9. OpenTelemetry Auto-Instrumentation

`llmlang` provides native OTEL span instrumentation with zero boilerplate. Tag a function definition with `M "otel" "span_name"` and the compiler auto-wraps the body with span entry/exit, timing, and trace context propagation.

### Auto-Instrumented Function

```llm
M "otel" "handle_request" : handle_request req
    + $ req 1
```

The compiler generates equivalent logic to:
1. Record start time (`llm_get_time_ns`)
2. Enter span (`llm_otel_enter_span`)
3. Execute function body
4. Record end time, emit span JSON, exit span

### Nested Spans

Nested auto-instrumented functions automatically propagate trace context via thread-local storage:

```llm
M "otel" "inner" : inner:int x:int
    + $ x 1

M "otel" "outer" : outer:int x:int
    L result @1 inner $ x
    + > result 10
```

### Output Configuration

| Environment Variable | Behavior |
| :--- | :--- |
| `OTEL_EXPORTER_OTLP_ENDPOINT` (unset) | Spans written to stdout as JSON lines. |
| `OTEL_EXPORTER_OTLP_ENDPOINT=http://...` | Spans sent via HTTP POST to the endpoint. |

### Manual Emission (`oe`)

The `oe` operator pushes payloads directly to the async MPSC queue:

```llm
// oe type arg1 arg2 arg3
// type 2 = stdout, type 3 = HTTP POST
oe 2 > payload "" ""
```

The standard library `lib/otel.llm` provides the `OtelLog` shape and `emit_span` wrapper for structured manual telemetry.
