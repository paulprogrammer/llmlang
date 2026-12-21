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
(
    if command -v flock >/dev/null 2>&1; then
        flock 9
    else
        lock_dir="$OUT.lock.d"
        while ! mkdir "$lock_dir" 2>/dev/null; do sleep 0.05; done
        trap 'rmdir "$lock_dir" 2>/dev/null || true' EXIT
    fi
    rebuilt=0
    if [ "$(cat "$OUT/obj/.flags" 2>/dev/null)" != "$FLAGS" ]; then
        rm -f "$OUT"/obj/*.o "$OUT/libllm_rt_test.a"
        echo "$FLAGS" > "$OUT/obj/.flags"
        rebuilt=1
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
        if [ ! -f "$o" ] || [ "$c" -nt "$o" ] || [ "$newest_h" -nt "$o" ]; then
            clang $FLAGS -c "$c" -o "$o" -I"$ROOT/src/runtime"
            rebuilt=1
        fi
    done
    for o in "$OUT"/obj/*.o; do
        [ -f "$o" ] || continue
        base="$(basename "$o" .o)"
        if [ ! -f "$ROOT/src/runtime/$base.c" ] && [ "$ROOT/src/runtime/$base.S" != "$CTX_ASM" ]; then
            rm -f "$o"
            rebuilt=1
        fi
    done
    if [ "$rebuilt" = "1" ] || [ ! -f "$OUT/libllm_rt_test.a" ]; then
        rm -f "$OUT/libllm_rt_test.a.$$"
        ar rcs "$OUT/libllm_rt_test.a.$$" "$OUT"/obj/*.o
        mv -f "$OUT/libllm_rt_test.a.$$" "$OUT/libllm_rt_test.a"
    fi
) 9> "$OUT.lock"

# Build the always-linked Rust runtime components (sorted to match llm-clang's
# shared cache directory so Cargo runs at most once across both).
RUST_ROOT="$ROOT/target/components/rust"
RUST_OUT="$RUST_ROOT/bytes+db+http+join+json+memory+tasks"
RUST_MANIFEST="$ROOT/lib/llm-components/Cargo.toml"
mkdir -p "$RUST_OUT"
need_rust=0
if [ ! -f "$RUST_OUT/libllm_components.a" ] || [ ! -f "$RUST_OUT/native-libs" ]; then
    need_rust=1
elif [ -n "$(find "$ROOT/lib" -name target -prune -o \( -name 'Cargo.toml' -o -name 'Cargo.lock' -o -name '*.rs' \) -newer "$RUST_OUT/libllm_components.a" -print 2>/dev/null)" ]; then
    need_rust=1
fi
if [ "$need_rust" = "1" ]; then
(
    if command -v flock >/dev/null 2>&1; then
        flock 9
    else
        lock_dir="$RUST_ROOT.lock.d"
        while ! mkdir "$lock_dir" 2>/dev/null; do sleep 0.05; done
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
                --features "bytes,db,http,join,json,memory,tasks" --target-dir "$RUST_ROOT/target" -- --print native-static-libs > "$log" 2>&1; then
            cat "$log"; exit 1
        fi
        native="$(sed -n 's/.*native-static-libs: //p' "$log" | tail -1)"
        if [ -n "$native" ]; then echo "$native" > "$RUST_OUT/native-libs.$$" && mv -f "$RUST_OUT/native-libs.$$" "$RUST_OUT/native-libs"; fi
        cp "$RUST_ROOT/target/release/libllm_components.a" "$RUST_OUT/libllm_components.a.$$"
        mv -f "$RUST_OUT/libllm_components.a.$$" "$RUST_OUT/libllm_components.a"
    fi
) 9> "$RUST_ROOT.lock"
fi
cp "$RUST_OUT/libllm_components.a" "$OUT/libllm_components.a.$$"
mv -f "$OUT/libllm_components.a.$$" "$OUT/libllm_components.a"
cp "$RUST_OUT/native-libs" "$OUT/native-libs.$$"
mv -f "$OUT/native-libs.$$" "$OUT/native-libs"
