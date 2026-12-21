# llmlang Setup Guide

## 0. Installing from a Release Tarball (No Rust Toolchain)

Prebuilt release tarballs (`llmlang-<platform>.tar.gz`) bundle the compiler (`llmlang`), standalone MCP server (`llm-mcp`), driver (`llm-clang`), prebuilt static runtime/component archives (`runtime/libllm_rt.a`, `runtime/libllm_components.a`), and component interfaces (`lib/`). Unpacking the archive gives a ready-to-link toolchain without installing Rust or Cargo:

```bash
tar -xzf llmlang-<platform>.tar.gz -C /opt/llmlang
ln -sf /opt/llmlang/llm-clang /opt/llmlang/llmlang /opt/llmlang/llm-mcp /usr/local/bin/
llm-clang app.llm -o app
```

- Only a host C linker driver (`clang`, `cc`, or `gcc`; override with `LLM_CC`) and the runtime shared libraries for any optional components you actually import (OpenSSL 3 for `tls`/`crypto`/`pg`/`fetch`/`jose`/`store_gcs`, SQLite 3 for `sqlite`, or `lib/duckdb/fetch_libduckdb.sh` for `duckdb`) are required.
- Unused components pull in zero extra shared libraries thanks to opt-in component resolution and section GC.
- Use `LLM_RUNTIME_DIR` to point `llm-clang` at an alternate `runtime/` directory, or `--sanitize` / `LLM_BUILD_RUNTIME=1` in a full source checkout when rebuilding the runtime from `src/runtime`.

## 1. Prerequisites (Building from Source)

1. **Rust Toolchain:** Stable Rust and Cargo (Rust edition 2024). Install via [rustup.rs](https://rustup.rs/).
2. **LLVM 22 & Clang:** The compiler targets LLVM 22 (`inkwell` `llvm22-1`) and `llm-clang` uses `clang` to link generated objects with the runtime and component libraries.
3. **System Libraries (for opt-in components):**
   - **OpenSSL 3** (`libssl-dev` / `openssl-devel` / `openssl@3`): used by `tls` (`https_serve`), `crypto`/`cms`, `fetch`, `pg`, `jose`, and `store_gcs`.
   - **SQLite 3** (`libsqlite3-dev` / `sqlite-devel`): used by `sqlite`.
   - **pkg-config** (`pkg-config` / `pkgconf`).
   - *(Optional)* **DuckDB C API**: fetched on demand via `lib/duckdb/fetch_libduckdb.sh` (pinned release, SHA-256 verified).

### Platform Package Commands

* **Ubuntu / Debian:**
  ```bash
  # Install LLVM 22
  wget https://apt.llvm.org/llvm.sh && chmod +x llvm.sh && sudo ./llvm.sh 22
  export LLVM_SYS_221_PREFIX=/usr/lib/llvm-22
  export PATH="/usr/lib/llvm-22/bin:$PATH"

  # Runtime & component dependencies (add valgrind and libclang-rt-22-dev for full test stages)
  sudo apt-get install -y libclang-common-22-dev libpolly-22-dev \
      libssl-dev libsqlite3-dev pkg-config
  ```
* **Fedora / RHEL:**
  ```bash
  sudo dnf install llvm-devel clang openssl-devel sqlite-devel pkgconf-pkg-config
  ```
* **macOS (Apple Silicon / Homebrew):**
  ```bash
  brew install llvm openssl@3 postgresql@17 pkg-config
  export LLVM_SYS_221_PREFIX="$(brew --prefix llvm)"
  export PATH="$(brew --prefix llvm)/bin:$(brew --prefix postgresql@17)/bin:$(brew --prefix openssl@3)/bin:$PATH"
  export PKG_CONFIG_PATH="$(brew --prefix openssl@3)/lib/pkgconfig"
  export OPENSSL_DIR="$(brew --prefix openssl@3)"
  ```
  *(On macOS, `pg` and `e2e_payables` integration tests run against a local Homebrew `postgresql@17` instance rather than containers.)*
* **Alpine Linux (`edge`):**
  ```bash
  apk add --no-cache rust cargo llvm22-dev clang-dev clang musl-dev \
      openssl openssl-dev pkgconf sqlite-dev bash zstd-dev libffi-dev gcc g++ make
  export LLVM_SYS_221_PREFIX=/usr/lib/llvm22
  export PATH="/usr/lib/llvm22/bin:$PATH"
  ```

## 2. Building from Source

```bash
# Build the compiler (x86_64 + aarch64 backends by default; add --features target-riscv for RISC-V)
cargo build --release --bin llmlang

# On macOS arm64, you can build with only the aarch64 backend:
# cargo build --release --bin llmlang --no-default-features --features target-aarch64

# Build the lightweight MCP server without LLVM (~1 MB)
cargo build --release --bin llm-mcp --no-default-features --target-dir target/mcp-only

chmod +x ./llm-clang ./llm-test
```

The compiler binary is at `target/release/llmlang`, the lightweight MCP server is at `target/mcp-only/release/llm-mcp`, and `./llm-clang` drives end-to-end compilation and linking.

## 3. Running Tests

```bash
# 1. Compiler & MCP Rust tests
cargo test

# 2. Rust runtime/component workspace unit tests
cargo test --manifest-path lib/Cargo.toml --workspace

# 3. Full self-hosted, C runtime, leak, link-closure, integration, and sanitizer suite
./llm-test

# 4. Run colocated M "test" unit tests in a single .llm file or directory
target/release/llmlang test tests/harness/pass_suite.llm

# 5. Harness, soak, and unwind lock checks
bash tests/harness/run_harness_tests.sh
bash tests/soak/run_soak.sh
bash tests/runtime/check_unwind_locks.sh
```

To include the DuckDB integration suite, fetch `libduckdb` once and export `PKG_CONFIG_PATH` before running `./llm-test`:
```bash
lib/duckdb/fetch_libduckdb.sh
export PKG_CONFIG_PATH="$PWD/target/deps/libduckdb-2.0.1/lib/pkgconfig"
```

## 4. Installation

Select the option that best fits your environment.

### Option 1: Full System Availability
Installs `llmlang`, `llm-clang` (driver), and `llm-mcp` (server) globally.

```bash
sudo cp target/release/llmlang /usr/local/bin/
sudo cp target/mcp-only/release/llm-mcp /usr/local/bin/
sudo cp llm-clang /usr/local/bin/
sudo chmod +x /usr/local/bin/llmlang /usr/local/bin/llm-mcp /usr/local/bin/llm-clang
```

### Option 2: User-Level (Standard PATH)
Deployment for the current user only (ensure `~/bin` or `~/.local/bin` is in your `$PATH`).

```bash
mkdir -p ~/bin
cp target/release/llmlang ~/bin/
cp target/mcp-only/release/llm-mcp ~/bin/
cp llm-clang ~/bin/
chmod +x ~/bin/llmlang ~/bin/llm-mcp ~/bin/llm-clang
```

### Option 3: Local Project Context
Encapsulates the toolchain within the project directory for CI pipelines or isolated builds.

```bash
mkdir -p ./bin
cp target/release/llmlang ./bin/
cp target/mcp-only/release/llm-mcp ./bin/
cp llm-clang ./bin/
chmod +x ./bin/llmlang ./bin/llm-mcp ./bin/llm-clang
```

## 5. Verification

Confirm the installation by querying the compiler version and built-in backends:

```bash
llmlang --version
```

## 6. Troubleshooting

- **LLVM Linking Errors:** Ensure `llvm-config` (v22) is in your `PATH` and `LLVM_SYS_221_PREFIX` points to your LLVM 22 prefix (e.g. `/usr/lib/llvm-22` on Debian/Ubuntu or `$(brew --prefix llvm)` on macOS). On Debian/Ubuntu, `libpolly-22-dev` is required by `llvm-sys`.
- **OpenSSL Not Found (macOS):** `openssl@3` is keg-only in Homebrew; export `PKG_CONFIG_PATH` and `OPENSSL_DIR` as shown above.
- **Test Timeouts on Slower Machines:** Set `LLM_TEST_TIME_SCALE=3` (or `0` to disable ceilings) when running `./llm-test`.
