#!/bin/bash
# Builds and runs the runtime C unit tests (tests/runtime/*_test.c) against
# the full core runtime. refcount_race_test.c links memory.c alone and is run
# by llm-test directly. Set LLM_C_TESTS_VALGRIND=1 to run them under valgrind.
# LLM_EXTRA_CFLAGS builds the runtime with extra flags, into
# $LLM_RT_TEST_OUT (default target/rt-test); llm-test uses this to run the
# context-switch tests against the portable ucontext fallback as well.
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
OUT="${LLM_RT_TEST_OUT:-$ROOT/target/rt-test}"
export LLM_RT_TEST_OUT="$OUT"
"$ROOT/tests/runtime/build_runtime.sh" || exit 1

if [ "$(uname -s)" = "Darwin" ]; then
    WHOLE=(-Wl,-force_load,"$OUT/libllm_rt_test.a")
    PIE_FLAGS=""
else
    WHOLE=(-Wl,--whole-archive "$OUT/libllm_rt_test.a" -Wl,--no-whole-archive)
    PIE_FLAGS="-fPIE -pie"
fi

RUST_NATIVE_LIBS=""
[ -f "$OUT/native-libs" ] && RUST_NATIVE_LIBS="$(cat "$OUT/native-libs")"

FAILED=0
# LLM_C_TESTS limits the run to the named tests (space separated).
for t in "$ROOT"/tests/runtime/*_test.c; do
    name="$(basename "$t" .c)"
    [ "$name" = "refcount_race_test" ] && continue
    if [ -n "$LLM_C_TESTS" ] && [[ " $LLM_C_TESTS " != *" $name "* ]]; then continue; fi
    bin="$OUT/$name"
    if ! clang -g -O1 -fexceptions $PIE_FLAGS $LLM_EXTRA_CFLAGS "$t" -I"$ROOT/src/runtime" -I"$ROOT/tests/runtime" -o "$bin" \
        "${WHOLE[@]}" "$OUT/libllm_components.a" $RUST_NATIVE_LIBS -lpthread -ldl -lm $LLM_EXTRA_LDFLAGS; then
        echo "[FAIL] $name (build)"
        FAILED=$((FAILED + 1))
        continue
    fi
    # LLM_C_TESTS_VALGRIND=1 runs each test under valgrind (memory errors
    # fail the test). Slower; use when touching tasks.c or memory.c.
    runner=()
    if [ "${LLM_C_TESTS_VALGRIND:-0}" = "1" ]; then
        runner=(valgrind -q --error-exitcode=99 --leak-check=no)
    fi
    if "${runner[@]}" "$bin" 2>"$OUT/$name.log"; then
        echo "[PASS] $name ($(tail -1 "$OUT/$name.log"))"
    else
        echo "[FAIL] $name"
        cat "$OUT/$name.log"
        FAILED=$((FAILED + 1))
    fi
done
exit $FAILED
