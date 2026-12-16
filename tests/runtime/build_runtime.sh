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
for c in "$ROOT"/src/runtime/*.c "$ROOT"/src/runtime/*.S; do
    [ -f "$c" ] || continue
    base="$(basename "$c")"
    o="$OUT/obj/${base%.*}.o"
    if [ "$c" -nt "$o" ] || [ "$newest_h" -nt "$o" ]; then
        clang $FLAGS -c "$c" -o "$o" -I"$ROOT/src/runtime"
    fi
done
for o in "$OUT"/obj/*.o; do
    stem="$ROOT/src/runtime/$(basename "$o" .o)"
    [ -f "$stem.c" ] || [ -f "$stem.S" ] || rm -f "$o"
done
rm -f "$OUT/libllm_rt_test.a"
ar rcs "$OUT/libllm_rt_test.a" "$OUT"/obj/*.o
