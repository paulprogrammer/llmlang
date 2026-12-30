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
echo ": main:int + 40 2" > test.llm

# 2. Build to binary
./llm-clang test.llm -o test_bin

# 3. Run
./test_bin
echo $?
# Output: 42
```

## 2. Compiler Configuration

`llmlang` supports external configuration via command-line flags or a JSON configuration file.

### Subcommands & CLI Options

In addition to compiling `.llm` files directly (`llmlang <INPUT> [OPTIONS]`), the compiler exposes four subcommands:
- `llmlang test <PATH> [--test-data-dir <DIR>] [--format <text|json>] [-I <PATH>]` — runs colocated `M "test"` unit test functions (see §7).
- `llmlang components <FILE>... [-I <PATH>]...` — resolves imported and manifest-implied components (`component.toml` `implies_drivers`, `implies_prefixes`, `implies_imports`) into link order for `llm-clang`.
- `llmlang docs <INPUT> [-I <PATH>]` — extracts `///` doc comments (file-level and per-symbol) as JSON.
- `llmlang strip-docs <INPUT>` — prints a `.llm` source file with `///` doc comment lines removed (preserving code and plain `//` comments).

| Flag | Description | Default |
| :--- | :--- | :--- |
| `-o <path>` | Set output binary/object path. | `a.out` |
| `-S, --emit-ir` | Emit LLVM IR instead of an object/binary. | `false` |
| `--emit-sig` | Emit a `.llmi` interface file alongside compilation (carries `///` doc comments into the `.llmi` as `//` lines when present). | `false` |
| `-I <path>` | Add a directory to the module and component search path (repeatable). | none |
| `-c, --config <file>` | Load a JSON config file. | `None` |
| `--threads <n>` | Number of worker threads in the compute pool (`LLM_THREADS` env overrides at runtime). | `8` |
| `--queue <n>` | Reserved runtime queue configuration parameter. | `64` |
| `--target <triple>` | Emit the object for another 64-bit target, e.g. `aarch64-unknown-linux-gnu` (`llmlang` only; `llm-clang` links for the host). | host |
| `--cpu <name>` | CPU to generate code for: `x86-64-v3` (default on x86_64), `generic` (default on aarch64/riscv64), `native` (the build machine), or an LLVM CPU name such as `x86-64-v2` or `neoverse-n1`. Also read from `LLM_CPU`; `llm-clang` passes it through. | `x86-64-v3` on x86_64, `generic` elsewhere |
| `--sanitize` | Instrument generated code with AddressSanitizer (`llm-clang` also builds C runtime/components with ASan + UBSan; equivalent to `LLM_SANITIZE=1`). | `false` |
| `--debug-router` | Emit `raw_path:` / `path:` / `method:` stdout trace lines in generated `rt` HTTP router dispatchers (also enabled by `LLM_DEBUG_ROUTER=1`; `llm-clang` passes it through). | `false` |

**Choosing a CPU.** By default, x86_64 builds target the `x86-64-v3` datacenter baseline (AVX, AVX2, FMA, BMI1/2 — standard on RHEL 10, AWS/GCP/Azure modern fleets, and GitHub Actions runners) so SoA columnar loops get 256-bit AVX2 vectorization without emitting AVX-512 instructions that crash with SIGILL on servers without AVX-512. Builds for aarch64 and riscv64 default to `generic`. Pass `--cpu native` on a host build to tune exclusively for the build machine, or `--cpu x86-64-v2` for pre-Haswell (2009–2013) x86_64 hardware. `--cpu native` with `--target` is E021.

**Sanitizer builds.** `LLM_SANITIZE=1 ./llm-clang prog.llm -o prog` (or `llm-clang --sanitize`) instruments the generated code with AddressSanitizer and builds the C runtime shims and C components with AddressSanitizer and UndefinedBehaviorSanitizer; LeakSanitizer reports unreleased memory at exit. Unlike valgrind (which requires `--cpu x86-64-v2` on AVX-512 machines), sanitizer builds check the default `x86-64-v3` (or `--cpu native`) code directly. Instrumented objects live apart from normal ones (`target/runtime-san`, `target/components-san`); the Rust runtime/component staticlib links uninstrumented (with allocations still routed through ASan's allocator). AddressSanitizer's documented typical cost is about 2x the run time and 3x the memory. Run with `ASAN_OPTIONS=detect_leaks=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1` (LeakSanitizer is Linux-only; leave `detect_leaks` out on macOS). `llm-test` runs every program, leak test and integration suite this way as its last stage (`LLM_TEST_SANITIZE=0` skips it; it also skips itself when clang cannot link the sanitizer runtimes).

**Code generation backends.** LLVM is linked into `llmlang` statically, and each backend adds its whole code generator to the binary, so backends are Cargo features: `target-x86` and `target-aarch64` by default, `target-riscv` on request (`cargo build --release --features target-riscv`). `llmlang --version` lists the backends a build contains; asking for a target whose backend is missing fails with E021 and names the feature to enable. Only 64-bit targets are accepted (the runtime assumes 64-bit integers and pointers); WebAssembly is not offered because the runtime needs threads and sockets.

**Runtime architectures.** The runtime switches between tasks with a few dozen lines of assembly per architecture (`src/runtime/ctx_x86_64.S`, `ctx_aarch64.S` with `hint #34` `bti c` landing pads and ELF `BTI, PAC` GNU property note, `ctx_riscv64.S`), saving and restoring per-task floating-point control state on all three (`MXCSR`/x87 on x86-64, `FPCR` on AArch64, and `fcsr` on RISC-V LP64D) so all three backends produce programs that run (including hardened `-mbranch-protection=standard` builds on AArch64). Each fresh task starts in `llm_task_entry`, which marks the bottom of the task's stack for debuggers and unwinders. On any other architecture the runtime falls back to `ucontext` (glibc or macOS only; musl is refused at build time because its usual stand-in, libucontext, loses floating-point registers on some architectures). The fallback makes a system call on every switch, about 7 times slower; `LLM_RT_CFLAGS=-DLLM_CTX_PORTABLE ./llm-clang ...` forces it for testing. `tests/runtime/run_cross_arch.sh` runs the runtime's task and panic tests on aarch64 and riscv64 under qemu.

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
  "max_threads": 4,
  "queue_size": 32
}
```

## 3. Temporal Logic (libtai Baseline)

`llmlang` uses a high-precision temporal model inspired by D.J. Bernstein's `libtai`. It distinguishes between **TAI64 labels** (atomic time) and **Calendar Time**.

*   **Atomic Now (`tn`) & Arithmetic (`tn+`, `tn-`):** `tn` returns the current TAI64 label as an `i64`; `tn+ t secs` and `tn- t1 t2` add or subtract seconds (note the space after `+`/`-`); `tns` returns nanoseconds; `tz` returns the local timezone name.
*   **Get Component (`tg T i`):** Decomposes a label into human-readable parts (0=Y, 1=M, 2=D, 3=H, 4=m, 5=S).
*   **Set Label (`ts Y M D H m S`):** Composes a TAI64 label from calendar parts.

Example:
```llm
I io stdout

: main:int
    L now tn
    L year tg $ now 0
    . ) @0 stdout sc "Current Year: " sc str > year "\n"
    0
```

## 4. Cross-Module Imports (`.llmi`)

`llmlang` supports modular programming via structural signature files with the `.llmi` (LLM Interface) extension.

### The `.llmi` Workflow
When you compile a module with an output path, `llmlang` automatically generates a `.llmi` file. This file contains the signatures of all exported symbols (`X`) and shape definitions.

1.  **Define Library (`math.llm`):**
    ```llm
    X : add:int x:int y:int + $ x $ y
    ```
2.  **Compile Library:**
    ```bash
    ./llm-clang -c math.llm -o math.o
    # Generates math.o and math.llmi
    ```
3.  **Import in Client (`main.llm`):**
    ```llm
    I math add
    : main:int @2 add 10 20
    ```
4.  **Link and Run:**
    ```bash
    ./llm-clang math.o main.llm -o main
    ./main
    ```

`llm-clang` handles linking multiple `.llm` and `.o` files automatically.

Mandatory parameter types, return types, and typed shape fields are written into the `.llmi` file (`: bill_total 2 -> money b:Bill n:int`, `# Bill number:str cents:money`, `: wire_ref 1 -> str ref:str`), so clients check calls against them (E024), handle `f64`/`i64` ABIs accurately, and transfer ownership deterministically according to declared types.

### Typed Parameters and Return Types
Every function return type, parameter, and shape field must declare its type (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle` for managed runtime/component handles such as `I io stdout`, database connections, HTTP requests, JSON handles, stores, or spools, or `<Shape>`):
```llm
# Bill number:str cents:money days_late:int

: late_fee:money b:Bill i:int
    L days G $ b days_late $ i
    ? gt $ days 0
        / * G $ b cents $ i 15 1000
        0
```
* **Mandatory declarations:** Missing or unknown types fail at compile time with `E022` (unknown shapes fail with `E006`, body/call mismatches fail with `E024`). `L` bindings infer their type from their value expression and must not carry `:type` (`L x:int 5` is `E022`).
* **Ownership:** the declared type settles ownership directly — `str`, `bytes`, and `handle` parameters belong to the callee (and are auto-dropped on return/unwind unless moved), numbers (`int`, `money`, `f64`, `bool`) are plain values, and shape instances are borrowed. Returning a borrowed shape parameter (or a `G` cell past its owner's scope) automatically emits `llm_dup` and yields an owned reference.
* **Shape parameters** carry their shape, so field typos are caught (`E007`) and `jn`, `insert`, and `get` work on them.

### Money and Floating-Point Conversions
`money` and `f64` are **separate, non-interchangeable types** in `llmlang`:
* **`money`** is a signed 64-bit integer scaled by `10000` (4 fixed decimal places, range roughly ±$922 trillion). Arithmetic with `💰+`, `💰-`, `💰*`, `💰/` and formatting with `💰str` stay exact in base 10.
* **`f64`** is an IEEE 754 binary64 floating-point value (passed and returned in hardware FP registers across both `llmlang` functions and `@ffi` calls such as `I json get_float`).

Passing an `f64` to a `money` parameter, storing an `f64` in a `money` field, or passing an `f64` to `💰+`/`💰-`/`💰*`/`💰/`/`💰str` fails at compile time with **E024**. Convert explicitly at the boundary using the built-in `num` FFI module:

| Function (`I num ...`) | Signature | Behavior |
| :--- | :--- | :--- |
| `num money` | `str/bytes -> money` | Exact base-10 string parse (up to 4 decimal places, **no float rounding**). Sets `err code = 400` and returns `0` on invalid input, >4 decimals, or overflow. |
| `num float` | `str/bytes -> f64` | Strict finite decimal/scientific parse (rejects whitespace, hex floats, `NaN`, `Inf` with `err code = 400`, returns `0.0`). |
| `num to_money` | `f64 -> money` | Converts `f64` units to `money` via `llround(x * 10000.0)` (**half away from zero**, e.g. `0.00005` → `0.0001`, `-0.00005` → `-0.0001`). Rejects `NaN`, `±Inf`, and out-of-range values with `err code = 400` and returns `0`. |
| `num to_float` | `money -> f64` | Converts `money` to `f64` (`(double)m / 10000.0`). |

**Best practices for financial code:**
1. **Prefer exact decimal ingestion when available.** Use `💰12.50` literals, `I num money` for decimal strings, `I json get_money` / `as_money` for JSON values, or typed `ju` (`# Line amount:money`) for JSON payloads so amounts never pass through binary floating-point.
2. **Use `I json get_float` + `I num to_money` when integrating with float APIs** (FX feeds, telemetry, scientific/ML scores, or untyped JSON numbers):
   ```llm
   I io stdout
   I json parse
   I json get_float
   I num money
   I num to_money
   I num to_float
   I err code

   : eur_to_usd:money eur:money fx:f64
       @1 to_money * @1 to_float $ eur $ fx

   : main:int
       L quote @1 parse "{\"eur_usd\":1.0825}"
       L fx @2 get_float $ quote "eur_usd"
       L invoice @1 money "1000.00"
       L usd @2 eur_to_usd $ invoice $ fx
       ? = @0 code 0
           . ) @0 stdout sc "USD " sc 💰str $ usd "\n"
             0
           1
   ```
3. **Accumulate totals in `money`, not `f64`.** Convert to `f64` only for non-decimal math (FX multiplication, ratios, compound interest) and round back to `money` once via `num to_money`. `f64` represents integers exactly up to ±2⁵³ (~$900 billion at 4 decimals before sub-cent rounding); always check `I err code` after `num to_money` on untrusted float inputs.
4. **Formatting:** use `💰str` for `money` (always 4 decimal places, e.g. `"-0.5000"`) and `str` for `int` or `f64` (e.g. `str 1.25` → `"1.25"`).

### Control Flow: Early Return (`R`) and Multi-Way `match`
Deeply nested `?` validation chains can be flattened with `R` (early return) and `match`:
* **`R <expr>` (Early Return):** Exits the current function immediately with `<expr>`, automatically dropping all remaining live owned bindings in LIFO order and closing any active `M "otel"` span via a shared exit block. When one branch of `?` (or an arm of `match`) ends in `R`, outer moves inside that diverging branch do not cause `E009` stack mismatches against surviving branches. `R` is disallowed inside `^` trap bodies/fallbacks or parallel tasks (`E029`), and type-checked against the function's declared return type (`E024`).
* **`match <scrutinee> <N> [pat body]... <default>`:** Evaluates `<scrutinee>` once and compares sequentially against `N` pattern expressions (`N` must be a non-negative integer literal). Supports `int`, `money`, `bool`, `f64`, `str`, `json`, `bytes`, `handle`, and `<Shape>` (including `0` null checks for pointer-like scrutinees). Patterns cannot consume/move variables (`E009`), pattern and arm types are checked (`E024`), and arm ownership moves are reconciled (`E009`, excluding `R` arms):
  ```llm
  : handle_code:str code:int
      . ? lt $ code 0
          R "invalid"
          0
      match $ code 3
          200 "ok"
          404 "not-found"
          409 "conflict"
          "other"
  ```

### String & Bytes Equality (`=`) and Unicode Folding (`I str`)
`=` performs **value equality** on `int`/`money`/`f64`/`bool`, **`str`/`json`** (UTF-8 contents via `llm_str_eq`), and **`bytes`** (byte contents via `llm_bytes_eq`), while keeping `= $ ref 0` as a null-pointer check (comparing `str` or `bytes` against a non-zero integer fails with `E024`).

For case-insensitive or accent/diacritic-insensitive comparisons, import from the built-in `str` module:

| Function (`I str ...`) | Signature | Behavior |
| :--- | :--- | :--- |
| `str eq` | `str str -> bool` | Exact UTF-8 equality (`flags = 0`). |
| `str eq_ci` | `str str -> bool` | Case-insensitive Unicode equality (`flags = 1`, handles e.g. `Straße` == `STRASSE`). Diacritics stay significant. |
| `str eq_flat` | `str str -> bool` | Case-insensitive AND diacritic-flattened (`flags = 3`, e.g. `São Paulo` == `sao paulo`, `CAFÉ` == `cafe`). |
| `str eq_opts` | `str str int -> bool` | Explicit flag bitmask: `0` exact, `1` case-fold (`STR_EQ_CASE`), `2` diacritic-flatten preserving case (`STR_EQ_DIACRITICS`), `3` both. |
| `str fold` | `str int -> str` | Returns an owned folded `str` applying the same flag bitmask (`0`–`3`). |

```llm
I str eq_ci
I str eq_flat
I str fold

: check_city:int city:str
    . ? = $ city 0 R 0 0
    . ? @2 eq_ci "Straße" "STRASSE" 0 ! "case-fold failed"
    ? @2 eq_flat $ city "sao paulo" 1 0
```

### Regex Performance, Cache Configuration, & Companion Wins

The regex operator (`sr`) is automatically backed by a transparent **per-OS-thread 64-entry LRU cache** inside `src/runtime/strings.c` (`llm_reg`). Callers do **not** manage compiled regex handles: the runtime caches `regex_t` per OS worker/carrier thread and evicts safely on thread exit and process teardown.

* **Environment configuration** (applied at startup or when configuring threads):
  * `LLM_REGEX_CACHE_SIZE`: per-thread capacity (`0..4096`, default `64`; `0` disables caching).
  * `LLM_REGEX_CACHE_POLICY`: eviction policy — `"lru"` (default), `"fifo"`, or `"off"`.
* **Runtime reconfiguration & introspection (`I str`)**:
  * `@2 regex_cache_config <cap:int> <policy:str>`: dynamically updates capacity and policy globally across threads (bumps an atomic generation counter so existing thread caches reset cleanly).
  * `@0 regex_cache_clear`: flushes all thread caches safely.
  * `@0 regex_cache_stats`: returns `"hits=<H> misses=<M> evictions=<E> entries=<N> cap=<C> policy=<P>"` for the calling thread.

**Two High-Leverage Companion Wins:**
1. **`REG_NOSUB` in `src/runtime/strings.c` (`llm_reg`):** Because `sr` calls `regexec(..., 0, NULL, 0)` and only returns a boolean match, `llm_reg` compiles patterns with `REG_EXTENDED | REG_NOSUB`. Skipping submatch capture tracking makes both `regcomp` and `regexec` faster and shrinks every cached `regex_t`.
2. **Use `=` instead of `sr` for exact matches (in `rt` and user code):** In `src/compiler/parser/router.rs`, HTTP methods (`"GET"`, `"POST"`, etc.) and static paths without `:param` lower directly to `=` (`llm_str_eq`) rather than `sr`, eliminating router regex traffic and keeping per-thread cache slots free for dynamic `:param` routes and user `sr` calls. **Guidance for llmlang authors:** always use `=` when comparing strings for exact equality (`= $ method "POST"`) and reserve `sr` for true regular-expression matching.

### Command-Line Arguments (`I args`)
Zero-parameter `main` functions automatically capture OS `argc`/`argv` at startup. Import from `I args` for either direct `argv` access (`count`, `get idx`, `program`) or re-entrant, handle-based `getopt`/`getopt_long` parsing (`parser spec`, `parser_from spec args_nl`, `add_arg`, `add_opt`, `next`, `value`, `opt`, `parse`, `has`, `opt_count`, `get_opt`, `get_opt_or`, `pos_count`, `pos`):
```llm
I args parser
I args add_opt
I args parse
I args has
I args get_opt_or
I args pos_count
I args pos

: main:int
    L p @1 parser "v"
    . @4 add_opt $ p "p" "port" 1
    . ? @1 parse $ p 0 R 1
    L port @3 get_opt_or $ p "port" "8080"
    L verbose @2 has $ p "v"
    ? gt sl $ port 0 $ verbose 0
```

* **Option lookup names fail silently:** `has`, `opt_count`, `get_opt`, and `get_opt_or` expect names **without leading dashes** (e.g. `"port"`, `"v"`). Lookups for an undeclared option name (including passing `"--port"`) return the default (`0`, `""`, or `fallback`) and clear `I err` silently rather than raising an error, so `get_opt_or p "--port" "8080"` always returns `"8080"`.
* **`next` vs `opt`:** `next` returns the declared canonical name without dashes (the short name if declared, e.g. `"v"` for both `-v` and `--verbose`, otherwise the long name). `opt` returns what the user actually typed with leading dashes (`"-v"` or `"--verbose"`). Match on `next` when iterating so both short and long forms hit the same branch; use `opt` when formatting diagnostics.

### Directory Listings & Filesystem IO (`I io`)
`I io` provides streaming, auto-closing directory cursors (`dir_open`, `dir_next` skipping `.`/`..`, `dir_close`, `entry_name`, `entry_path`, `entry_type`, `entry_is_dir`, `entry_is_file`, `entry_is_symlink`, `entry_size`, `entry_mtime` as TAI64) alongside path management (`mkdir`, `mkdir_all`, `rmdir`, `remove`, `rename`, `exists`, `is_dir`, `is_file`, `is_symlink`, `file_size`, `file_mtime`, `cwd`, `chdir`). Failures map `errno` to HTTP-style `I err code` values (`404`, `403`, `409`, `400`, `500`):
```llm
I io dir_open
I io dir_next
I io entry_is_file
I io dir_close

: count_files:int dh:handle acc:int
    ? @1 dir_next $ dh
        @2 count_files $ dh + $ acc @1 entry_is_file $ dh
        $ acc

: main:int
    L dh @1 dir_open "."
    . ? = $ dh 0 R 1 0
    L n @2 count_files $ dh 0
    . @1 dir_close $ dh
    ? gt $ n -1 0 1
```

### JSON Inspection & Unpacking (`I json` & `ju`)
`I json` supports object getters (`get`, `get_int`, `get_float`, `get_bool`, `get_money`, `get_str`, `get_obj`, `get_arr`, `has`), node-level extractors for primitive arrays and root scalars (`is_null`, `type_of`, `as_int`, `as_float`, `as_bool`, `as_money`, `as_str`), and lexicographically sorted object key iteration (not document order) via `obj_len`, `obj_key`, and $O(N)$ `keys` returning a JSON array handle, setting `I err code` (`404` on missing key, `400` on type/handle/index error) and clearing it on success. `ju` unpacks columnar SoA (`jp`), single JSON objects (`jpo`), and arrays of row objects (`jpa`) directly into typed shapes.

### Keyed Maps (`I dict`)
`I dict` provides an O(1) insertion-ordered hash map from `str` to typed values (`int`, `money`, `f64`, `str`, `bytes`), backed by auto-dropped, thread-safe handles (`new`, `len`, `has`, `remove`, `clear`, `key_at`, `set_{int,money,float,str,bytes}`, `get_{int,money,float,str,bytes}`, and `get_{int,money,float,str}_or`). `dict` does not distinguish `int` from `money` — both share the same 64-bit integer slot, so `set_int d "k" 1` followed by `get_money d "k"` returns `0.0001` with no error.

### Growable Shapes (`A`) & Row-0 Record Access (`x.f`)
Start with `N Shape 0` and append zero-initialized rows with `A inst` (returns the new row index and grows column storage geometrically in place; `sl inst` reports rows in use separately from allocated capacity). Borrowed `G` cells remain valid across `A`. For single-row record shapes, `x.f` reads row 0 (`G $ x f 0`) and `S x.f val` writes row 0 (`S $ x f 0 val`).

### String & Bytes Helpers (`I str` / `I bytes`)
In addition to equality and Unicode folding, `I str` provides `cmp` (3-way unsigned byte order: `-1`/`0`/`1`), `trim`, `trim_left`, `trim_right`, `repeat`, `pad_left`/`pad_right` (Unicode scalar width), and `rfind`. `I bytes` adds `cmp` alongside `at` (inlined as a bounds-checked load on typed `bytes`), `find`, `rfind`, `slice`, `concat`, base64/base64url, hex, and file I/O. Unlike other modules, `I bytes` decoders (`from_b64`, `from_b64url`, `from_hex`) and `read_file` do not set `I err`; they signal failure only by returning null (`0`).

### Doc Comments (`///`)
Contiguous `///` lines directly above a top-level definition document that symbol (file-level `///` comments are separated from the first declaration by a blank line). `///` comments are carried into `.llmi` files as `//` lines by `--emit-sig`, preferred over plain `//` notes by `llm-mcp`, extracted as JSON by `llmlang docs <file>`, and removed by `llmlang strip-docs <file>`.

### Standard Libraries
* **Arbitrary-precision numbers (`lib/bignum.llm`)**: Import `I bignum ...` for pure-llmlang arbitrary-precision `BigInt` (`bi_from_int`, `bi_to_int`, `bi_from_str`, `bi_to_str`, `bi_add`, `bi_sub`, `bi_mul`, `bi_div`, `bi_rem`, comparisons/signs) and arbitrary-scale `BigDecimal` (`bd_from_bigint`, `bd_from_str`, `bd_to_str`, `bd_add`, `bd_sub`, `bd_mul`, `bd_div`, `bd_round` with `round_trunc` / `round_half_away` / `round_half_even`, and `bd_from_money` / `bd_to_money`). Zero native dependencies; compile alongside `lib/bignum.llm` (or `-I lib`) and inspect `lib/bignum.llmi` for full signatures.
* For common math functions (sin, cos, abs, etc.), see the [llmlang-math](https://github.com/paulprogrammer/llmlang-math) implementation. It serves as a reference for creating and importing portable modules.

## 5. Language Quick Reference

| Operation | Syntax | Description |
| :--- | :--- | :--- |
| **Define** | `: name:ret p1:type ... body` | Define a function with mandatory return and parameter types (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle`, `<Shape>`). |
| **Export** | `X ...` | Mark a definition for external consumption. |
| **Apply** | `func args` / `@<n> func args` | Call a function (`@<n>` is optional for known functions in scope, including forward refs and 0-arg calls; explicit `@<n>` still checks arity with `E024`; call imports by bare name). |
| **Branch** | `? cond t f` | Conditional branch (`t` if `cond` is non-zero, else `f`; `cond` cannot be `f64`). |
| **Guard** | `?! cond body` | 2-operand guard without dummy else `0` (desugars to `? cond body 0`). |
| **Group** | `[ expr ]` | Optional single-expression grouping (no codegen effect; reports operand miscounts as `E001` at `[` or `]`). |
| **Return** | `R expr` | Early return from the current function (drops live owned bindings cleanly; disallowed in `^`/parallel with `E029`). |
| **Match** | `match s N [p b]... d` | Multi-way value match (`N` arms + default `d`; supports `int`/`money`/`bool`/`f64`/`str`/`json`/`bytes`/`handle`/`<Shape>`). |
| **Move** | `> x` / `> ^idx` | Consume a variable (Affine Ownership). |
| **Borrow** | `x` / `$ x` / `$ ^idx` | Read a variable without consuming (bare names are preferred inside expressions; keep `$` at function body start and for De Bruijn borrows). |
| **De Bruijn** | `^0`, `^1` | Reference variables by scope depth. |
| **Shape** | `# Name f1:type1 f2:type2 ...` | Define a Struct of Arrays memory layout; every field must be typed. |
| **New** | `N Name count` | Allocate a new zero-initialized refcounted SoA instance (`RT_TYPE_SOA`; `count` may be `0`). |
| **Get** | `G instance f idx` / `x.f` | Load value from SoA column (`x.f` reads row 0 of `x`). |
| **Set** | `S instance f idx v` / `S x.f v` | Store value to SoA column (drops any replaced `str`/`bytes`/`json` cell; `S x.f v` writes row 0). |
| **Append** | `A instance` | Append one zero-initialized row (growing storage geometrically in place) and return its index. |
| **Let** | `L name val body` | Create a local binding (type inferred from `val`; do not write `:type`). |
| **Import** | `I mod sym1 [sym2 ...]` | Import one or more symbols from `mod` on one line (resolved via built-in modules or `<mod>.llmi`). |
| **Compare** | `=`, `ne`, `<`, `lt`, `gt`, `ge`, `le` | Compare values (`1`/`0`). `=`/`ne` check value equality/inequality on numbers, `str`/`json`, and `bytes`, and null checks against `0`. `ge`/`le`/`gt`/`lt`/`<` use ordered IEEE 754 `f64` semantics (`NaN` -> `0`; `ne` is `une`). |
| **Modulo** | `% a b` | Truncated remainder on `int`/`money` (`% 10 3` is `1`, `% -7 3` is `-1`). Traps on zero; rejects `f64`. |
| **Bitwise** | `&`, `\|`, `xor` | Bitwise AND, OR, XOR. |
| **String** | `"text"` / `"""..."""` | Escaped single-line string (`\n`, `\t`, `\r`, `\\`, `\"`) or raw multiline string (no backslash escaping; strips one leading newline). |
| **Len** | `sl str\|inst\|ch` | Byte length of `str`, row count of `<Shape>`, or buffered item count of `chan:<T>` (use `I bytes len` for `bytes`). |
| **Concat** | `sc s1 s2` | Concatenate two strings. |
| **Sub** | `ss s start len` | Extract substring. |
| **Loc** | `sf s pat` | Find index of pattern in string. |
| **Regex** | `sr s regex` | Match string against regex (`REG_EXTENDED \| REG_NOSUB`, cached per OS thread via 64-entry LRU; prefer `=` for exact matches). |
| **FileOpen** | `fo path mode` | Open a file `handle` (same as `I file open`). |
| **System** | `( h`, `) h s` | Read/Write using a `handle` (`I io stdin`/`stdout`/`stderr`, `fo`, HTTP handles; raw fds fail with E024; `(` uses dynamic `getline` with no 4 KiB cap). |
| **Stringify**| `str int\|f64` | Convert integer or `f64` to string. |
| **Split** | `sp s d idx` | Field `idx` of `s` split on literal delimiter `d`; empty fields are preserved (`sp "a,,b" "," 1 == ""`). |
| **JSON** | `jp inst`, `jpo inst idx`, `jpa inst`, `ju json "Shape"` | Columnar SoA JSON (`jp`), row object (`jpo`), row array (`jpa`), and validating JSON unpack (`ju`, accepting columnar, single-object, or row-array JSON). |
| **Par** | `par lim N [n e]... join` | Bounded heterogeneous fan-out/fan-in (`1..=64` branches, `lim` `1..=1024`). |
| **Fan** | `fan lim cnt i t a v init red` | Bounded dynamic `0..cnt` fan-out with ordered sequential reduction (`red`). |
| **ParMap**| `pmap lim inst "f" fn` | Bounded parallel SoA column map over `"f"` with 1-arg function `fn`. |
| **Chan** | `chan T cap`, `csend`/`csend_to`, `crecv`/`crecv_to`, `cclose` | Typed bounded FIFO channels (`chan:<T>`, `sl ch` = length; `408`/`410`/`499`). |
| **Map** | `map inst "f" func` | Map 1-arg function over SoA column `"f"`. |
| **Filter** | `flt inst func` | Filter SoA instance by predicate taking all shape fields in declared order. |
| **Join** | `jn l r "key" "Out"` | In-memory inner equi-join of two SoA instances (`"lkey=rkey"` for differing names). |
| **Money** | `💰12.50`, `💰+`, `💰-`, `💰*`, `💰/` | 4-decimal fixed-point literals and math (rejects raw `f64`). |
| **MoneyStr**| `💰str money` | Format `money` value to string (`"-0.5000"`). |
| **Panic** | `! message` | Unwind to nearest trap (or abort task/process) with error message (`!` is NOT logical negation). |
| **Trap**  | `^ try fall` | Catch panic and run fallback (when not a De Bruijn index). |
| **Time**  | `tn`, `tn+`, `tn-`, `tg`, `ts` | TAI64 (`tn`, `tn+ t s`, `tn- a b`) and Calendar primitives. |
| **TimeNano**| `tns` | High-resolution monotonic time (nanoseconds). |
| **TimeZone**| `tz` | Get local timezone name. |
| **Env** | `env key` | Access system environment variables. |
| **HTTP Client**| `http method url body` | Make an HTTP request (links `fetch`). |
| **HTTP Server**| `srv op arg`, `hdr req name` | Low-level HTTP server (`0` listen, `1` method, `2` path, `3` body, `4` close) and header lookup. |
| **HTTP Router**| `rt port N [m p h]... fb` | Concurrent coroutine HTTP router with `:param` paths (enable trace logging with `--debug-router`). |
| **Metadata** | `M tag val target` | Attach metadata (`"test"`, `"otel"`, `"guard"`, `"deny"`, etc.) to a definition. |
| **OtelEmit** | `oe type a1 a2 a3` | Push telemetry payload to async MPSC queue. |
| **Sequence** | `. e1 e2` | Evaluate e1 then e2, returning e2. |

**Important Syntax Rules:**
* **Reserved exact-word uppercase keywords:** `N`, `G`, `S`, `A`, `M`, `X`, `L`, `I`, `R` are standalone keywords (`E002` if used alone as a name, including with `:type`); multi-character identifiers beginning with them (`InvoiceRow`, `StoredFile`, `Ledger`, `Amount`) are valid.
* **Reserved lowercase keywords:** `match par fan pmap chan csend csend_to crecv crecv_to cclose map flt http srv rt hdr env fo jp jpo jpa ju jn oe sl sc ss sf sr sp tn tns tz tg ts str gt lt ge le ne xor` cannot be used as identifiers.
* **Function bodies cannot start with a bare variable or bare function call:** write `: id:int x:int $ x`, `> x`, `@N fn ...`, or `[ fn ... ]`, never `: id:int x:int x` or `: main:int dbl 3` (the latter fails with `E022`).
* **Module top-level declarations:** only `:`, `#`, `I`, `X`, and `M` are allowed at module top level; stray expressions or extra trailing tokens after a function body fail at compile time with `E001`.
* **Negative numbers:** write `-1` / `-2.5` with no space; `- 5 3` (with a space) is subtraction. Booleans are `1` and `0` (`true`/`false` are not keywords).
* **Money vs. modulo:** `💰` is money and `%` is always modulo. Put a space after `%`: the pre-2.0 money spellings (`%5`, `%+ a b`, `%str m`) fail with **E033**, which names the `💰` replacement.
* **Porting Python `%` and `//`:** Python rounds division toward negative infinity, while `/` and `%` truncate toward zero. The results differ only when the operands have opposite signs and the division is inexact: Python's `-7 % 3` is `2` and `-7 // 3` is `-3`, while `% -7 3` is `-1` and `/ -7 3` is `-2`. If both operands are known to be non-negative, use `%` and `/` directly. Otherwise use these helpers, which do not overflow:

  ```llm
  : py_mod:int a:int b:int
      L m % $ a $ b
      ? = $ m 0 0 ? lt xor $ m $ b 0 + $ m $ b $ m

  : py_floordiv:int a:int b:int
      L m % $ a $ b
      L q / $ a $ b
      ? = $ m 0 $ q ? lt xor $ m $ b 0 - $ q 1 $ q
  ```

  Two differences remain: `INT64_MIN` with a divisor of `-1` traps (Python gives `0` for `%` and promotes `//` to a big integer), and `f64` operands to `%` are rejected with `E024`.

## 6. Business Logic Example

```llm
I io stdout

# Bill id:int amount:money

: process_tax:money amt:money
    💰* $ amt 💰1.15  // 15% Tax

: main:int
    L b N Bill 1
    . S $ b id 0 101
    . S $ b amount 0 💰1000.00
    L taxed map > b "amount" process_tax
    L total G $ taxed amount 0
    L msg sc "Total with Tax: " 💰str > total
    . ) @0 stdout sc > msg "\n"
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
: add:int a:int b:int
    + $ a $ b

M "test" "addition works" : test_add_ok:int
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
[mcp-guide.md](./mcp-guide.md)).

The harness's own validation suite lives at `tests/harness/run_harness_tests.sh`. Compiled test harness binaries are cached by content/toolchain/`.llmi` SHA-256 fingerprint under `LLM_TEST_CACHE_DIR` (defaults to `$TMPDIR/llmlang-test-cache-<user>`; set `LLM_TEST_CACHE_DIR=off` or `0` to disable caching). Old entries are evicted by mtime when exceeding `LLM_TEST_CACHE_MAX_BYTES` (default `256 MiB`) or `LLM_TEST_CACHE_MAX_ENTRIES` (default `64`), and abandoned `.staging-*` directories older than 1 hour are reaped automatically. Sustained keep-alive HTTP + SQLite + panic-unwind soak and RSS/FD verification lives at `tests/soak/run_soak.sh` (profiles `--profile quick|medium|overnight`, `--dry-run`, CSV/JSON telemetry; see [design/release-and-soak.md](./design/release-and-soak.md)), and panic-unwind lock/ABI checks run in `tests/runtime/check_unwind_locks.sh`.

## 8. Understanding Diagnostics

Compiler and MCP `get_diagnostics` diagnostics emit structured messages of the form `CODE (file:line): <actionable explanation>` (for example `E024` type mismatches or `E002` reserved keyword hints). Refer to [diagnostics.md](./diagnostics.md) for the complete `E000`–`E033` mapping, [STABILITY.md](../STABILITY.md) for `2.x` SemVer compatibility guarantees, and [driver-sdk.md](./driver-sdk.md) for building 3rd-party `LlmDriverV1` database drivers.

## 9. OpenTelemetry Auto-Instrumentation

`llmlang` provides native OTEL span instrumentation with zero boilerplate. Tag a function definition with `M "otel" "span_name"` and the compiler auto-wraps the body with span entry/exit, timing, and trace context propagation.

### Auto-Instrumented Function

```llm
M "otel" "handle_request" : handle_request:int req:int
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

## 10. Runtime Shutdown & Error Reporting
* **Last Error (`I err`):** Core runtime calls (`fo`/`I file open`, `(`, `)`, `I io` dir/fs, `I args`, `sr`, `I json` parse/getters/extractors/`ju`, `I num`, `I db`, `I crypto`, `I cms`, `I http` helpers) set a per-task error (`I err code` / `I err msg`, cleared via `I err clear` or on subsequent success). Exception: `I bytes` decoders (`from_b64`, `from_b64url`, `from_hex`) and `read_file` signal failure only by returning null (`0`) without setting `I err`.
* **Bounded Shutdown (`LLM_SHUTDOWN_TIMEOUT_MS`):** At process exit, `llm_runtime_shutdown` drains structured-concurrency compute (`LLM_THREADS` worker pool, `LLM_MAX_FORK_DEPTH` default `8`) and blocking pool workers (`LLM_BLOCKING_THREADS`, default `4`) up to `LLM_SHUTDOWN_TIMEOUT_MS` (default `5000` ms), flushes OTel spans, and cancels/terminates service carrier threads cleanly.
* **Runtime Limits:** `LLM_HTTP_MAX_BODY` (10 MiB), `LLM_HTTP_MAX_HEADER` (64 KiB), `MAX_HEADERS` (100/request), `LLM_HTTP_MAX_CONNECTIONS` (1024), `LLM_HTTP_HEADER_TIMEOUT_MS` (`10000` ms), `LLM_HTTP_BODY_TIMEOUT_MS` (`30000` ms), `LLM_HTTP_IDLE_TIMEOUT_MS` (`5000` ms), `LLM_HTTP_WRITE_TIMEOUT_MS` (`30000` ms), `LLM_HTTP_DRAIN_MS` (`10000` ms), outbound `DEFAULT_MAX_RESPONSE` (64 MiB), `http fetch` max request headers (32), outbound idle pool (`32` total / `8` per host / `60s`), `LLM_CARRIERS` (default `min(ncpu, 64)`), `LLM_TASK_STACK_KB` (`8192` KiB), `LLM_OTEL_STACK_DEPTH` (256), `LLM_OTEL_QUEUE_MAX` (`16384`), coroutine `STACK_CACHE_CAP` (32/carrier). See [runtime-internals.md](./runtime-internals.md) for the complete table.

## 11. Upgrading from v2.0.x to v2.1
When upgrading existing `.llm` sources from v2.0.3 to v2.1:
* **New reserved keywords:** `A` (standalone uppercase keyword), `ge`, `le`, and `ne` (lowercase keywords) are reserved and can no longer be used as identifiers (`E002`). Multi-character identifiers starting with `A` (`Amount`, `A1`) remain valid.
* **Stricter compile-time checks on code accepted by v2.0.3:**
  * Trailing tokens or stray expressions after a function body fail with `E001`.
  * Lowercase shape names fail with `E022`.
  * Duplicate function parameter names fail with `E023`.
  * `f64` conditions in `?` / `?!` and `f64` operands to bitwise `&` / `|` / `xor` fail with `E024`.
  * Duplicate imported shapes fail with `E028`.
