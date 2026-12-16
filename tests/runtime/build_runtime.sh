#!/bin/bash
# Builds the core runtime into target/rt-test/libllm_rt_test.a for the C
# unit tests. Prints the link flags the tests need.
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/target/rt-test"
mkdir -p "$OUT/obj"
for c in "$ROOT"/src/runtime/*.c; do
    o="$OUT/obj/$(basename "$c" .c).o"
    if [ "$c" -nt "$o" ] || [ "$ROOT/src/runtime/common.h" -nt "$o" ]; then
        clang -g -O1 -fexceptions -funwind-tables -fPIC -c "$c" -o "$o" -I"$ROOT/src/runtime" $LLM_EXTRA_CFLAGS
    fi
done
rm -f "$OUT/libllm_rt_test.a"
ar rcs "$OUT/libllm_rt_test.a" "$OUT"/obj/*.o
