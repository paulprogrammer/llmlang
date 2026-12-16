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
| `-S, --emit-ir` | Emit LLVM IR instead of binary. | `false` |
| `-c, --config <file>` | Load a JSON config file. | `None` |
| `--parallel <n>` | Complexity threshold for auto-parallelism. | `50` |
| `--threads <n>` | Number of worker threads in the pool. | `8` |
| `--queue <n>` | Work-stealing queue size. | `64` |
| `--target <triple>` | Emit the object for another 64-bit target, e.g. `aarch64-unknown-linux-gnu` (`llmlang` only; `llm-clang` links for the host). | host |
| `--cpu <name>` | CPU to generate code for: `native` (the build machine), or an LLVM CPU name such as `x86-64-v2`, `x86-64-v3` or `neoverse-n1`. Also read from `LLM_CPU`; `llm-clang` passes it through. | `native` for host builds, `generic` for `--target` |

**Choosing a CPU.** A host build is tuned for the machine that compiles it, instruction set extensions included. A binary built on an AVX-512 workstation dies with SIGILL (illegal instruction) on a server or container host without AVX-512, so name a baseline for anything deployed elsewhere: `--cpu x86-64-v2` runs on any x86-64 server from roughly 2009 on, `x86-64-v3` (AVX2) on most from 2015 on. valgrind cannot decode AVX-512 either; `llm-test` builds its leak tests with `x86-64-v2` for that reason. `--cpu native` with `--target` is E021.

**Sanitizer builds.** `LLM_SANITIZE=1 ./llm-clang prog.llm -o prog` (or `llm-clang --sanitize`) instruments the generated code with AddressSanitizer and builds the C runtime and components with AddressSanitizer and UndefinedBehaviorSanitizer; LeakSanitizer reports unreleased memory at exit. It keeps the native CPU, so it checks the AVX-512 code valgrind cannot run. Instrumented objects live apart from normal ones (`target/runtime-san`, `target/components-san`); Rust components link uninstrumented. AddressSanitizer's documented typical cost is about 2x the run time and 3x the memory. Run with `ASAN_OPTIONS=detect_leaks=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1` (LeakSanitizer is Linux-only; leave `detect_leaks` out on macOS). `llm-test` runs every program, leak test and integration suite this way as its last stage (`LLM_TEST_SANITIZE=0` skips it; it also skips itself when clang cannot link the sanitizer runtimes).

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

### Typed Parameters
A parameter may declare its type with the shape-field types (`int`, `money`, `f64`, `bool`, `str`, `bytes`) or a shape name:
```llm
# Bill number:str cents:money days_late:int

: late_fee b:Bill i:int
    L days G $ b days_late $ i
    ? gt $ days 0
        / * G $ b cents $ i 15 1000
        0
```
* The type settles ownership: a `str` or `bytes` parameter belongs to the function, numbers are plain values (an amount of 99000000000 is never mistaken for a pointer), and a shape instance is borrowed.
* A shape parameter carries its shape, so field typos are caught (E007) and `jn`, `insert` and `get` work on it.
* Calls are checked: `@2 late_fee $ vendors 0` with a `Vendor` instance fails with E024, as does passing `"12.50"` to a `money` parameter.
* Untyped parameters keep working as before; typed and untyped parameters mix. 

### Standard Libraries
For common math functions (sin, cos, abs, etc.), see the [llmlang-math](https://github.com/paulprogrammer/llmlang-math) implementation. It serves as a reference for creating and importing portable modules.

## 5. Language Quick Reference

| Operation | Syntax | Description |
| :--- | :--- | :--- |
| **Define** | `: name p1 p2 body` | Define a function. Parameters may be typed: `: late_fee b:Bill days:int memo:str`. |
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
| **Stringify**| `str i64` | Convert integer to string. |
| **Split** | `sp s d idx` | Field `idx` of `s` split on the literal delimiter `d`; empty fields are skipped. |
| **JSON** | `jp inst`, `ju json "Shape"` | Serialize to/Deserialize from JSON. |
| **Map** | `map inst "f" func` | Map function over SoA column. |
| **Filter** | `flt inst func` | Filter SoA instance by predicate. |
| **Money** | `%+`, `%-`, `%*`, `%/` | Fixed-point precision math. |
| **MoneyStr**| `%str money` | Format money value to string. |
| **Panic** | `! message` | Abort execution with error message (also maps to ``` ` ```). |
| **Trap**  | `^ try fall` | Catch panic and run fallback (when not a De Bruijn index). |
| **Time**  | `tn`, `tg`, `ts` | TAI64 and Calendar primitives. |
| **TimeNano**| `tns` | High-resolution monotonic time (nanoseconds). |
| **TimeZone**| `tz` | Get local timezone name. |
| **Env** | `env key` | Access system environment variables. |
| **HTTP Client**| `http method url body` | Make an HTTP request. |
| **HTTP Server**| `srv op arg` | HTTP server socket manager operations. |
| **Metadata** | `M tag val target` | Attach key-value metadata to a definition. |
| **OtelEmit** | `oe type a1 a2 a3` | Push telemetry payload to async MPSC queue. |
| **Sequence** | `. e1 e2` | Evaluate e1 then e2, returning e2. |

## 6. Business Logic Example

```llm
# Invoice id amount

: process_tax inv
    %* $ inv %1.15  // 15% Tax

: main
    L i N Invoice 1
    . S $ i id 0 101
    . S $ i amount 0 %1000.00
    L taxed map > i "amount" process_tax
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

Every compile, program run, server script and integration suite runs under a ceiling of about 3x its slowest observed time (10 s minimum), so a wedged test fails with `timed out after Ns` instead of stalling the run. Each stage prints its elapsed time as it finishes, and a table of stage times precedes the summary. `LLM_TEST_TIME_SCALE=N` multiplies every ceiling (CI uses 3; `0` disables them), and `LLM_TEST_TIMES=file.tsv` records each item's duration, for recalibrating the ceilings in `llm-test` and `tests/integration/run_integration.sh` after a real change in test cost.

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
M "otel" "inner" : inner x
    + $ x 1

M "otel" "outer" : outer x
    L result @ inner $ x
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
