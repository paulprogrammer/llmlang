#!/bin/bash
# Builds and runs the runtime C unit tests (tests/runtime/*_test.c) against
# the full core runtime. refcount_race_test.c links memory.c alone and is run
# by llm-test directly.
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
"$ROOT/tests/runtime/build_runtime.sh" || exit 1

if [ "$(uname -s)" = "Darwin" ]; then
    WHOLE=(-Wl,-force_load,"$ROOT/target/rt-test/libllm_rt_test.a")
else
    WHOLE=(-Wl,--whole-archive "$ROOT/target/rt-test/libllm_rt_test.a" -Wl,--no-whole-archive)
fi

FAILED=0
for t in "$ROOT"/tests/runtime/*_test.c; do
    name="$(basename "$t" .c)"
    [ "$name" = "refcount_race_test" ] && continue
    bin="$ROOT/target/rt-test/$name"
    if ! clang -g -O1 -fPIE -pie "$t" -I"$ROOT/src/runtime" -I"$ROOT/tests/runtime" -o "$bin" \
        "${WHOLE[@]}" -lpthread -ldl -lcurl -lmbedtls -lmbedx509 -lmbedcrypto -lsqlite3 $LLM_EXTRA_LDFLAGS; then
        echo "[FAIL] $name (build)"
        FAILED=$((FAILED + 1))
        continue
    fi
    if "$bin" 2>"$ROOT/target/rt-test/$name.log"; then
        echo "[PASS] $name ($(tail -1 "$ROOT/target/rt-test/$name.log"))"
    else
        echo "[FAIL] $name"
        cat "$ROOT/target/rt-test/$name.log"
        FAILED=$((FAILED + 1))
    fi
done
exit $FAILED
