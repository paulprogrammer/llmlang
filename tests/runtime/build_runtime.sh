#!/bin/bash
# Builds the core runtime into $LLM_RT_TEST_OUT (default target/rt-test)
# as libllm_rt_test.a for the C unit tests. C and assembly (.S) sources;
# LLM_EXTRA_CFLAGS adds flags (for example -DLLM_CTX_PORTABLE), and a change
# of flags rebuilds every object.
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${LLM_RT_TEST_OUT:-$ROOT/target/rt-test}"
mkdir -p "$OUT/obj"
FLAGS="-g -O1 -fexceptions -funwind-tables -fPIC $LLM_EXTRA_CFLAGS"
if [ "$(cat "$OUT/obj/.flags" 2>/dev/null)" != "$FLAGS" ]; then
    rm -f "$OUT"/obj/*.o
    echo "$FLAGS" > "$OUT/obj/.flags"
fi
newest_h="$(ls -t "$ROOT"/src/runtime/*.h | head -1)"
case "$(uname -m)" in
    x86_64|amd64) CTX_ASM="$ROOT/src/runtime/ctx_x86_64.S" ;;
    aarch64|arm64) CTX_ASM="$ROOT/src/runtime/ctx_aarch64.S" ;;
    riscv64) CTX_ASM="$ROOT/src/runtime/ctx_riscv64.S" ;;
    *) CTX_ASM="" ;;
esac
rt_srcs=("$ROOT"/src/runtime/*.c)
if [ -n "$CTX_ASM" ]; then rt_srcs+=("$CTX_ASM"); fi
for c in "${rt_srcs[@]}"; do
    [ -f "$c" ] || continue
    base="$(basename "$c")"
    o="$OUT/obj/${base%.*}.o"
    if [ "$c" -nt "$o" ] || [ "$newest_h" -nt "$o" ]; then
        clang $FLAGS -c "$c" -o "$o" -I"$ROOT/src/runtime"
    fi
done
for o in "$OUT"/obj/*.o; do
    base="$(basename "$o" .o)"
    [ -f "$ROOT/src/runtime/$base.c" ] || [ "$ROOT/src/runtime/$base.S" = "$CTX_ASM" ] || rm -f "$o"
done
rm -f "$OUT/libllm_rt_test.a"
ar rcs "$OUT/libllm_rt_test.a" "$OUT"/obj/*.o

# Build the always-linked Rust runtime components (bytes, join, json, db, memory, http, tasks)
# into the shared component cache so C runtime tests link cleanly.
RUST_ROOT="$ROOT/target/components/rust"
RUST_OUT="$RUST_ROOT/bytes+join+json+db+memory+http+tasks"
RUST_MANIFEST="$ROOT/lib/llm-components/Cargo.toml"
mkdir -p "$RUST_OUT"
(
    if command -v flock >/dev/null 2>&1; then
        flock 9
    else
        lock_dir="$RUST_ROOT.lock.d"
        while ! mkdir "$lock_dir" 2>/dev/null; do sleep 0.1; done
        trap 'rmdir "$lock_dir" 2>/dev/null || true' EXIT
    fi
    need_rust=0
    if [ ! -f "$RUST_OUT/libllm_components.a" ] || [ ! -f "$RUST_OUT/native-libs" ]; then
        need_rust=1
    elif [ -n "$(find "$ROOT/lib" -name target -prune -o \( -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name '*.rs' \) -newer "$RUST_OUT/libllm_components.a" -print 2>/dev/null)" ]; then
        need_rust=1
    fi
    if [ "$need_rust" = "1" ]; then
        if [ ! -f "$RUST_OUT/native-libs" ]; then
            rm -f "$RUST_ROOT/target/release/libllm_components.a" "$RUST_ROOT/target/release/deps/libllm_components"*.a
        fi
        log="$RUST_OUT/cargo.log"
        if ! CARGO_TERM_COLOR=never cargo rustc --color never --release --quiet --lib --manifest-path "$RUST_MANIFEST" --no-default-features \
                --features "bytes,join,json,db,memory,http,tasks" --target-dir "$RUST_ROOT/target" -- --print native-static-libs > "$log" 2>&1; then
            cat "$log"; exit 1
        fi
        native="$(sed -n 's/.*native-static-libs: //p' "$log" | tail -1)"
        if [ -n "$native" ]; then echo "$native" > "$RUST_OUT/native-libs"; fi
        cp "$RUST_ROOT/target/release/libllm_components.a" "$RUST_OUT/libllm_components.a"
    fi
) 9> "$RUST_ROOT.lock"
cp "$RUST_OUT/libllm_components.a" "$OUT/libllm_components.a"
cp "$RUST_OUT/native-libs" "$OUT/native-libs"
