#!/bin/bash
# End-to-end test simulating a downstream user installing a binary release:
# - Packs dist_dir into a tarball and unpacks into a fresh install directory
# - Removes all write permissions (chmod -R a-w) on the install directory
# - Invokes binaries via symlinks from an unrelated temp workspace
# - Strips cargo and rustc from PATH to guarantee zero Rust toolchain use
set -eo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="${1:-$ROOT/dist}"

if [ ! -x "$DIST_DIR/llm-clang" ] || [ ! -x "$DIST_DIR/llmlang" ] || [ ! -f "$DIST_DIR/runtime/libllm_components.a" ]; then
    echo "Error: '$DIST_DIR' is not a packaged release directory (run scripts/package-release.sh first)" >&2
    exit 1
fi

TROOT="$(mktemp -d "${TMPDIR:-/tmp}/llm-dist-test.XXXXXX")"
INSTALL="$TROOT/install"
SYM_BIN="$TROOT/bin"
WORK="$TROOT/work"
SHADOW_ROOT="$TROOT/nocargo"
mkdir -p "$INSTALL" "$SYM_BIN" "$WORK" "$SHADOW_ROOT"

cleanup() {
    chmod -R u+w "$INSTALL" 2>/dev/null || true
    rm -rf "$TROOT"
}
trap cleanup EXIT

# Pack & unpack as a user would from a release tarball, then lock it read-only.
tar -czf "$TROOT/llmlang-dist.tar.gz" -C "$DIST_DIR" .
tar -xzf "$TROOT/llmlang-dist.tar.gz" -C "$INSTALL"
chmod -R a-w "$INSTALL"

ln -s "$INSTALL/llm-clang" "$SYM_BIN/llm-clang"
ln -s "$INSTALL/llmlang" "$SYM_BIN/llmlang"
ln -s "$INSTALL/llm-mcp" "$SYM_BIN/llm-mcp"

# Construct a PATH without cargo or rustc (even when /usr/bin contains both
# clang and cargo, as on Alpine Linux).
build_no_cargo_path() {
    local out_path="$SYM_BIN" idx=0 dir sdir name
    local IFS=':'
    for dir in $PATH; do
        [ -d "$dir" ] || continue
        if [ -e "$dir/cargo" ] || [ -e "$dir/rustc" ]; then
            sdir="$SHADOW_ROOT/d$idx"
            idx=$((idx + 1))
            mkdir -p "$sdir"
            for entry in "$dir"/*; do
                [ -e "$entry" ] || continue
                name="$(basename "$entry")"
                case "$name" in
                    cargo|cargo-*|rustc|rustdoc|rust-gdb*|rust-lldb|rustup*) continue ;;
                esac
                ln -s "$entry" "$sdir/$name" 2>/dev/null || true
            done
            out_path="$out_path:$sdir"
        else
            out_path="$out_path:$dir"
        fi
    done
    printf '%s\n' "$out_path"
}

NO_CARGO_PATH="$(build_no_cargo_path)"
if PATH="$NO_CARGO_PATH" command -v cargo >/dev/null 2>&1 || PATH="$NO_CARGO_PATH" command -v rustc >/dev/null 2>&1; then
    echo "FAIL: failed to exclude cargo/rustc from test PATH" >&2
    exit 1
fi

needed() {
    if [ "$(uname -s)" = "Darwin" ]; then
        otool -L "$1" | tail -n +2 | awk '{print $1}' | xargs -n1 basename
    else
        readelf -d "$1" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p'
    fi
}

check_closure() {
    local name="$1" bin="$2" want="$3" deny="$4" libs
    libs="$(needed "$bin" | tr '\n' ' ')"
    if [ -n "$want" ] && ! echo "$libs" | grep -Eq "$want"; then
        echo "FAIL prebuilt/$name: expected library matching /$want/, got: $libs" >&2
        exit 1
    fi
    if [ -n "$deny" ] && echo "$libs" | grep -Eq "$deny"; then
        echo "FAIL prebuilt/$name: must not load /$deny/, got: $libs" >&2
        exit 1
    fi
    echo "[PASS] prebuilt/$name closure: $libs"
}

run_in_work() {
    (cd "$WORK" && env PATH="$NO_CARGO_PATH" "$@")
}

# 0. Compiler binary shared-library allowlist (rejects unused z3 / unexpected libs)
if [ "$(uname -s)" = "Darwin" ]; then
    comp_libs="$(otool -L "$INSTALL/llmlang" | tail -n +2 | awk '{print $1}')"
    if echo "$comp_libs" | grep -Eq 'libz3'; then
        echo "FAIL prebuilt/llmlang-deps: must not link libz3: $comp_libs" >&2
        exit 1
    fi
    bad_libs="$(echo "$comp_libs" | grep -Ev '^(/usr/lib/|/System/Library/|.*/libzstd(\.[0-9]+)*\.dylib$)' || true)"
    if [ -n "$bad_libs" ]; then
        echo "FAIL prebuilt/llmlang-deps: unexpected dylib(s): $bad_libs" >&2
        exit 1
    fi
    echo "[PASS] prebuilt/llmlang-deps: $(echo "$comp_libs" | tr '\n' ' ')"
elif command -v readelf >/dev/null 2>&1; then
    comp_libs="$(readelf -d "$INSTALL/llmlang" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p')"
    if echo "$comp_libs" | grep -Eq 'libz3|libcurl|libpq|libsqlite3|libduckdb|libssl|libcrypto|libmbed'; then
        echo "FAIL prebuilt/llmlang-deps: disallowed shared library: $comp_libs" >&2
        exit 1
    fi
    if ldd --version 2>&1 | grep -qiE "glibc|gnu libc"; then
        allow='^(libc\.so|libm\.so|libdl\.so|libpthread\.so|librt\.so|libgcc_s\.so|libstdc\+\+\.so|ld-linux.*\.so|libz\.so|libzstd\.so|libtinfo\.so|libxml2\.so|libffi\.so|libedit\.so|libncurses.*\.so)'
    else
        allow='^(ld-musl-|libc\.musl-|libLLVM.*\.so|libgcc_s\.so|libstdc\+\+\.so|libz\.so|libzstd\.so|libffi\.so|libxml2\.so)'
    fi
    bad_libs="$(echo "$comp_libs" | grep -Ev "$allow" || true)"
    if [ -n "$bad_libs" ]; then
        echo "FAIL prebuilt/llmlang-deps: unexpected shared library(s): $bad_libs" >&2
        exit 1
    fi
    echo "[PASS] prebuilt/llmlang-deps: $(echo "$comp_libs" | tr '\n' ' ')"
fi

# 1. Core-only program (compiled from outside the repo without -I flags)
cat > "$WORK/hello.llm" <<'EOF'
I io stdout
I json stringify

: main:int
    . ) @0 stdout "hello prebuilt\n"
    0
EOF
run_in_work "$SYM_BIN/llm-clang" "$WORK/hello.llm" -o "$WORK/hello"
out="$(run_in_work "$WORK/hello")"
[ "$out" = "hello prebuilt" ] || { echo "FAIL prebuilt/core output: '$out'" >&2; exit 1; }
check_closure "core" "$WORK/hello" "" 'libssl|libcrypto|libsqlite3|libmbed|libduckdb|libpq|libcurl'

# 2. sqlite component (auto-implied by "sqlite", no -I flag, no cargo)
run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/link/sqlite_ledger.llm" -o "$WORK/sqlite_ledger"
run_in_work "$WORK/sqlite_ledger"
check_closure "sqlite" "$WORK/sqlite_ledger" "libsqlite3" 'libssl|libcrypto|libmbed|libduckdb|libpq|libcurl'

# 3. Runtime-selected driver without component import must NOT pull libsqlite3
run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/link/runtime_driver.llm" -o "$WORK/runtime_driver"
DB_DRIVER=sqlite run_in_work "$WORK/runtime_driver"
check_closure "runtime_driver" "$WORK/runtime_driver" "" 'libsqlite3|libssl|libcrypto|libmbed|libduckdb|libpq|libcurl'

# 4. pg component (pure Rust over OpenSSL, no -I flag)
if pkg-config --exists openssl 2>/dev/null || [ -d /opt/homebrew/opt/openssl@3 ] || [ -d /usr/local/opt/openssl@3 ]; then
    run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/integration/pg/ap_ledger.llm" -o "$WORK/pg_only"
    check_closure "pg" "$WORK/pg_only" 'libssl|libcrypto' 'libpq|libsqlite3|libmbed|libduckdb|libcurl'
fi

# 5. Prebuilt C components: tls & crypto
run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/link/tls_api.llm" -o "$WORK/tls_api"
check_closure "tls" "$WORK/tls_api" "libssl" 'libmbed|libsqlite3|libduckdb|libpq|libcurl'

run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/link/sign_remittance.llm" -o "$WORK/sign_remittance"
check_closure "crypto" "$WORK/sign_remittance" "libcrypto" 'libmbed|libsqlite3|libduckdb|libpq|libcurl'

# 6. duckdb component (auto-discover duckdb.pc when fetched in target/deps)
DUCK_PC="$ROOT/target/deps/libduckdb-2.0.1/lib/pkgconfig"
if pkg-config --exists duckdb 2>/dev/null || [ -f "$DUCK_PC/duckdb.pc" ]; then
    PKG_CONFIG_PATH="${PKG_CONFIG_PATH:-}${PKG_CONFIG_PATH:+:}$DUCK_PC" \
        run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/integration/duckdb/spend_analytics.llm" -o "$WORK/spend_analytics"
    check_closure "duckdb" "$WORK/spend_analytics" "libduckdb" 'libssl|libcrypto|libsqlite3|libmbed|libpq|libcurl'
fi

# 7. llmlang test harness using symlinked read-only install
cat > "$WORK/unit.llm" <<'EOF'
: double:int x:int
    * $ x 2

M "test" "math" : test_double:int
    L r @ double 21
    . ? = $ r 42 0 ! "expected 42"
    0
EOF
test_out="$(run_in_work "$SYM_BIN/llmlang" test "$WORK/unit.llm")"
echo "$test_out" | grep -q "1 passed, 0 failed" || { echo "FAIL prebuilt/llmlang-test: $test_out" >&2; exit 1; }
echo "[PASS] prebuilt/llmlang test"

# 8. llm-mcp version/no-LLVM smoke check
if command -v readelf >/dev/null 2>&1; then
    mcp_libs="$(readelf -d "$INSTALL/llm-mcp" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' | tr '\n' ' ')"
    if echo "$mcp_libs" | grep -Eiq 'libLLVM|libclang'; then
        echo "FAIL prebuilt/llm-mcp links LLVM: $mcp_libs" >&2
        exit 1
    fi
fi
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}' \
    | python3 -c '
import subprocess, sys
p = subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
p.stdin.write(sys.stdin.read())
p.stdin.flush()
line = p.stdout.readline()
p.terminate()
p.wait(timeout=5)
assert "\"serverInfo\"" in line, line
' "$SYM_BIN/llm-mcp" || { echo "FAIL prebuilt/llm-mcp initialize" >&2; exit 1; }
echo "[PASS] prebuilt/llm-mcp"

# 8b. Public 3P Driver SDK header bundled & compiles a working plugin without cargo
if [ ! -f "$INSTALL/include/llmlang_driver.h" ]; then
    echo "FAIL prebuilt/driver-sdk: include/llmlang_driver.h missing" >&2
    exit 1
fi
CC_SDK="${LLM_CC:-$(command -v clang || command -v cc || command -v gcc)}"
SDK_EXT=".so"
SDK_MAC_FLAGS=""
if [ "$(uname -s)" = "Darwin" ]; then
    SDK_EXT=".dylib"
    SDK_MAC_FLAGS="-undefined dynamic_lookup"
fi
"$CC_SDK" -O2 -shared -fPIC -I"$INSTALL/include" \
    "$ROOT/tests/integration/driver_plugin/mock3p_driver.c" \
    $SDK_MAC_FLAGS -o "$WORK/libmock3p_sdk$SDK_EXT"
chmod 755 "$WORK/libmock3p_sdk$SDK_EXT"
run_in_work "$SYM_BIN/llm-clang" "$ROOT/tests/integration/driver_plugin/driver_plugin_app.llm" -o "$WORK/driver_plugin_sdk"
DRIVER_TEST_MODE=positive MOCK3P_SO="$WORK/libmock3p_sdk$SDK_EXT" \
    run_in_work "$WORK/driver_plugin_sdk" | grep -q "POSITIVE_OK" \
    || { echo "FAIL prebuilt/driver-sdk positive run failed" >&2; exit 1; }
echo "[PASS] prebuilt/driver-sdk"

# 9. Negative check: --sanitize on read-only binary install must fail cleanly
set +e
san_err="$(LLM_SANITIZE=1 run_in_work "$SYM_BIN/llm-clang" "$WORK/hello.llm" -o "$WORK/hello_san" 2>&1)"
san_rc=$?
set -e
if [ "$san_rc" -eq 0 ] || ! echo "$san_err" | grep -q "source checkout"; then
    echo "FAIL prebuilt/sanitize-guard: rc=$san_rc msg='$san_err'" >&2
    exit 1
fi
echo "[PASS] prebuilt/sanitize-guard ($san_err)"

echo "All prebuilt release artifact checks passed (read-only install, symlinked, zero cargo)."
