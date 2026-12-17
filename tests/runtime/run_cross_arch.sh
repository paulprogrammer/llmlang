#!/bin/bash
# Runs the context-switch, panic-unwinding and scheduler C tests on other
# architectures, in Alpine (musl) containers under qemu user emulation.
# Needs podman and qemu binfmt handlers (Fedora: qemu-user-static). Not
# part of llm-test: each architecture takes several minutes under qemu.
#
#   tests/runtime/run_cross_arch.sh              # aarch64 and riscv64
#   tests/runtime/run_cross_arch.sh riscv64
#
# Each run also checks that the portable (ucontext) fallback is refused on
# musl at build time.
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ARCHES=("$@")
[ ${#ARCHES[@]} -eq 0 ] && ARCHES=(arm64 riscv64)
IMAGE="${LLM_CROSS_IMAGE:-docker.io/library/alpine:3.21}"

INNER='set -e
apk add --no-cache clang build-base cargo rust openssl-dev pkgconf mbedtls-dev sqlite-dev linux-headers bash >/dev/null
cp -r /src /work && cd /work && rm -rf target/rt-test
LLM_C_TESTS="ctx_test panic_unwind_test tasks_test" bash tests/runtime/run_c_tests.sh 2>&1 | grep -E "^\[(PASS|FAIL)\]|FAIL" || true
if clang -DLLM_CTX_PORTABLE -c src/runtime/ctx.c -o /tmp/ctx.o -Isrc/runtime 2>/tmp/err; then
  echo "[FAIL] portable context switch built on musl"
elif grep -q "libucontext on musl is not safe" /tmp/err; then
  echo "[PASS] portable context switch refused on musl"
else
  echo "[FAIL] portable context switch: unexpected error"; cat /tmp/err
fi'

FAILED=0
for arch in "${ARCHES[@]}"; do
    echo "== $arch"
    out="$(podman run --rm --arch "$arch" -v "$ROOT:/src:ro,Z" "$IMAGE" sh -c "$INNER" 2>&1)"
    echo "$out"
    if echo "$out" | grep -q "^\[FAIL\]" || ! echo "$out" | grep -q "^\[PASS\] tasks_test"; then
        FAILED=$((FAILED + 1))
    fi
done
exit $FAILED
