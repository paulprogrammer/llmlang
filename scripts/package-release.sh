#!/bin/bash
# Packages a standalone binary distribution with prebuilt runtime and
# component static archives so end users only need a C linker (clang/cc/gcc),
# never Rust/Cargo or runtime C sources.
set -eo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

OUT="dist"
LLMLANG_BIN="target/release/llmlang"
MCP_BIN="target/mcp-only/release/llm-mcp"
CARGO_TARGET_DIR="$ROOT/target/components/rust/target"

while [ $# -gt 0 ]; do
    case "$1" in
        --out) OUT="$2"; shift 2 ;;
        --llmlang) LLMLANG_BIN="$2"; shift 2 ;;
        --mcp) MCP_BIN="$2"; shift 2 ;;
        --cargo-target-dir) CARGO_TARGET_DIR="$2"; shift 2 ;;
        *)
            echo "Usage: $0 [--out DIR] [--llmlang PATH] [--mcp PATH] [--cargo-target-dir DIR]" >&2
            exit 1
            ;;
    esac
done

[ -x "$LLMLANG_BIN" ] || { echo "Error: llmlang binary not found at $LLMLANG_BIN" >&2; exit 1; }
[ -x "$MCP_BIN" ] || { echo "Error: llm-mcp binary not found at $MCP_BIN" >&2; exit 1; }
[ -x "./llm-clang" ] || { echo "Error: ./llm-clang not found" >&2; exit 1; }

CC_BIN=""
if [ -n "${LLM_CC:-}" ]; then
    CC_BIN="$LLM_CC"
else
    for cand in clang cc gcc; do
        if command -v "$cand" >/dev/null 2>&1; then
            CC_BIN="$cand"
            break
        fi
    done
fi
[ -n "$CC_BIN" ] || { echo "Error: no C compiler found (tried clang, cc, gcc)" >&2; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT/runtime" "$OUT/lib"

cp -f "$LLMLANG_BIN" "$OUT/llmlang"
cp -f "$MCP_BIN" "$OUT/llm-mcp"
cp -f "./llm-clang" "$OUT/llm-clang"
chmod +x "$OUT/llmlang" "$OUT/llm-mcp" "$OUT/llm-clang"

echo "0. Checking compiler shared-library allowlist..."
if [ "$(uname -s)" = "Darwin" ]; then
    comp_libs="$(otool -L "$OUT/llmlang" | tail -n +2 | awk '{print $1}')"
    if echo "$comp_libs" | grep -Eq 'libz3'; then
        echo "Error: packaged llmlang must not link libz3: $comp_libs" >&2
        exit 1
    fi
    bad_libs="$(echo "$comp_libs" | grep -Ev '^(/usr/lib/|/System/Library/|.*/libzstd(\.[0-9]+)*\.dylib$)' || true)"
    if [ -n "$bad_libs" ]; then
        echo "Error: packaged llmlang links unexpected dylib(s): $bad_libs" >&2
        exit 1
    fi
elif command -v readelf >/dev/null 2>&1; then
    comp_libs="$(readelf -d "$OUT/llmlang" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p')"
    if echo "$comp_libs" | grep -Eq 'libz3|libcurl|libpq|libsqlite3|libduckdb|libssl|libcrypto|libmbed'; then
        echo "Error: packaged llmlang links disallowed shared library: $comp_libs" >&2
        exit 1
    fi
    if ldd --version 2>&1 | grep -qiE "glibc|gnu libc"; then
        allow='^(libc\.so|libm\.so|libdl\.so|libpthread\.so|librt\.so|libgcc_s\.so|libstdc\+\+\.so|ld-linux.*\.so|libz\.so|libzstd\.so|libtinfo\.so|libxml2\.so|libffi\.so|libedit\.so|libncurses.*\.so)'
    else
        allow='^(ld-musl-|libc\.musl-|libLLVM.*\.so|libgcc_s\.so|libstdc\+\+\.so|libz\.so|libzstd\.so|libffi\.so|libxml2\.so)'
    fi
    bad_libs="$(echo "$comp_libs" | grep -Ev "$allow" || true)"
    if [ -n "$bad_libs" ]; then
        echo "Error: packaged llmlang links unexpected shared library(s): $bad_libs" >&2
        exit 1
    fi
fi

# Extra include paths for macOS Homebrew (openssl@3)
EXTRA_CFLAGS=""
if [ "$(uname -s)" = "Darwin" ]; then
    if command -v brew >/dev/null 2>&1; then
        BREW_PREFIX="$(brew --prefix)"
        OPENSSL_PREFIX="${OPENSSL_DIR:-$(brew --prefix openssl@3 2>/dev/null || echo "$BREW_PREFIX/opt/openssl@3")}"
        EXTRA_CFLAGS="-I$OPENSSL_PREFIX/include -I$BREW_PREFIX/include"
    else
        EXTRA_CFLAGS="-I/opt/homebrew/opt/openssl@3/include -I/usr/local/opt/openssl@3/include -I/opt/homebrew/include -I/usr/local/include"
    fi
fi

OBJ_WORK="$(mktemp -d "${TMPDIR:-/tmp}/llm-pkg.XXXXXX")"
trap 'rm -rf "$OBJ_WORK"' EXIT

RT_DIR="$ROOT/src/runtime"
UNWIND_FLAGS="-fexceptions -funwind-tables"
RT_SECTION_FLAGS=""
if [ "$(uname -s)" != "Darwin" ]; then
    RT_SECTION_FLAGS="-ffunction-sections -fdata-sections"
fi

echo "1. Building prebuilt core runtime (libllm_rt.a)..."
mkdir -p "$OBJ_WORK/rt"
case "$(uname -m)" in
    x86_64|amd64) CTX_ASM="$RT_DIR/ctx_x86_64.S" ;;
    aarch64|arm64) CTX_ASM="$RT_DIR/ctx_aarch64.S" ;;
    riscv64) CTX_ASM="$RT_DIR/ctx_riscv64.S" ;;
    *) CTX_ASM="" ;;
esac
rt_srcs=("$RT_DIR"/*.c)
[ -n "$CTX_ASM" ] && rt_srcs+=("$CTX_ASM")
rt_objs=()
for src in "${rt_srcs[@]}"; do
    [ -f "$src" ] || continue
    obj="$OBJ_WORK/rt/$(basename "${src%.*}").o"
    "$CC_BIN" -O2 $UNWIND_FLAGS $RT_SECTION_FLAGS -fPIC -c "$src" -o "$obj" -I"$RT_DIR" $EXTRA_CFLAGS
    rt_objs+=("$obj")
done
ar rcs "$OUT/runtime/libllm_rt.a" "${rt_objs[@]}"

echo "2. Determining core Rust native-static-libs..."
CORE_FEATS="bytes,join,json,db,memory,http,tasks"
CORE_LOG="$OBJ_WORK/core-rust.log"
if ! CARGO_TERM_COLOR=never cargo rustc --color never --release --quiet --lib \
        --manifest-path "$ROOT/lib/llm-components/Cargo.toml" \
        --no-default-features --features "$CORE_FEATS" \
        --target-dir "$CARGO_TARGET_DIR" -- --print native-static-libs > "$CORE_LOG" 2>&1; then
    cat "$CORE_LOG" >&2
    exit 1
fi
NATIVE_LIBS="$(sed -n 's/.*native-static-libs: //p' "$CORE_LOG" | tail -1)"
if [ -z "$NATIVE_LIBS" ]; then
    if [ "$(uname -s)" = "Darwin" ]; then
        NATIVE_LIBS="-lSystem -lc -lm"
    else
        NATIVE_LIBS="-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc"
    fi
fi
printf '%s\n' "$NATIVE_LIBS" > "$OUT/runtime/native-libs"

echo "3. Building prebuilt all-components Rust archive (libllm_components.a)..."
ALL_FEATS="bytes,join,json,db,memory,http,tasks,spool,store,sqlite,fetch,pg,duckdb,jose,oauth,multipart,store_gcs,tls,crypto,redis,mongodb,compute"
ALL_LOG="$OBJ_WORK/all-rust.log"
if ! CARGO_TERM_COLOR=never cargo rustc --color never --release --quiet --lib \
        --manifest-path "$ROOT/lib/llm-components/Cargo.toml" \
        --no-default-features --features "$ALL_FEATS" \
        --target-dir "$CARGO_TARGET_DIR" > "$ALL_LOG" 2>&1; then
    cat "$ALL_LOG" >&2
    exit 1
fi
cp -f "$CARGO_TARGET_DIR/release/libllm_components.a" "$OUT/runtime/libllm_components.a"

if command -v strip >/dev/null 2>&1; then
    echo "3b. Stripping debug symbols from prebuilt runtime archives (preserving .symtab and .eh_frame)..."
    for ar_file in \
        "$OUT/runtime/libllm_rt.a" \
        "$OUT/runtime/libllm_components.a"; do
        [ -f "$ar_file" ] || continue
        if [ "$(uname -s)" = "Darwin" ]; then
            strip -S "$ar_file"
        else
            strip --strip-debug "$ar_file"
        fi
        command -v ranlib >/dev/null 2>&1 && ranlib "$ar_file"
    done
fi

echo "4. Copying client library interfaces and stdlib modules..."
if [ -f "$ROOT/include/llmlang_driver.h" ]; then
    mkdir -p "$OUT/include"
    cp -f "$ROOT/include/llmlang_driver.h" "$OUT/include/llmlang_driver.h"
fi
for f in "$ROOT"/lib/*.llm "$ROOT"/lib/*.llmi; do
    [ -f "$f" ] && cp -f "$f" "$OUT/lib/"
done
for comp_dir in "$ROOT"/lib/*; do
    [ -d "$comp_dir" ] || continue
    [ -f "$comp_dir/component.toml" ] || continue
    comp_name="$(basename "$comp_dir")"
    mkdir -p "$OUT/lib/$comp_name"
    cp -f "$comp_dir/component.toml" "$OUT/lib/$comp_name/"
    for llmi in "$comp_dir"/*.llmi; do
        [ -f "$llmi" ] && cp -f "$llmi" "$OUT/lib/$comp_name/"
    done
done
if [ -f "$ROOT/lib/duckdb/fetch_libduckdb.sh" ]; then
    cp -f "$ROOT/lib/duckdb/fetch_libduckdb.sh" "$OUT/lib/duckdb/fetch_libduckdb.sh"
    chmod +x "$OUT/lib/duckdb/fetch_libduckdb.sh"
fi

if [ -f "$ROOT/LLM_SPEC.txt" ]; then
    mkdir -p "$OUT/spec"
    cp -f "$ROOT/LLM_SPEC.txt" "$OUT/spec/LLM_SPEC.txt"
    for sp in "$ROOT"/docs/spec/*.txt; do
        [ -f "$sp" ] && cp -f "$sp" "$OUT/spec/"
    done
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
LIBC_KIND="system"
if [ "$(uname -s)" = "Linux" ]; then
    if (ldd --version 2>&1 || true) | grep -qi musl; then
        LIBC_KIND="musl"
    else
        LIBC_KIND="glibc"
    fi
fi
cat > "$OUT/runtime/manifest.txt" <<EOF
version=$VERSION
os=$(uname -s)
arch=$(uname -m)
libc=$LIBC_KIND
core_native_libs=$NATIVE_LIBS
rust_features=$ALL_FEATS
archives=libllm_rt.a,libllm_components.a
EOF

chmod -R a+rX "$OUT"
echo "Packaged release distribution at $OUT (version=$VERSION, $(uname -s)/$(uname -m)/$LIBC_KIND)"
