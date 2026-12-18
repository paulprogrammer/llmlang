#!/usr/bin/env bash
# Checks tests/lib/timing.sh: ceilings stop wedged commands (and the
# processes they started) promptly, and never touch commands that finish.
# Prints [PASS]/[FAIL] lines for llm-test.
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# The ceilings under test, unaffected by the calling run's settings.
unset LLM_TEST_TIME_SCALE LLM_TEST_TIMES
. "$ROOT/tests/lib/timing.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

check() {
    if [ "$2" = "$3" ]; then
        echo "[PASS] timing: $1"
    else
        echo "[FAIL] timing: $1 (expected $3, got $2)"
    fi
}

# A command that finishes keeps its exit status.
rc=0; run_limited 5 true || rc=$?
check "finishing command passes" "$rc" 0
rc=0; run_limited 5 sh -c 'exit 3' || rc=$?
check "failing command keeps its status" "$rc" 3

# A wedged command is stopped at the ceiling, with status 124.
t0=$(llm_now); rc=0
run_limited 1 sleep 30 || rc=$?
took=$(llm_since "$t0")
check "wedged command times out with 124" "$rc" 124
check "timeout arrives near the ceiling" "$(awk -v t="$took" 'BEGIN { print (t < 5) }')" 1

# A server script that leaves a process behind: the ceiling also stops the
# background process (timeout signals its whole process group), so a
# wedged test cannot keep a port or the terminal.
rc=0
run_limited 1 bash -c "sleep 30 & echo \$! > '$WORK/child'; wait" || rc=$?
check "wedged script times out" "$rc" 124
sleep 0.3
if kill -0 "$(cat "$WORK/child")" 2>/dev/null; then
    kill "$(cat "$WORK/child")" 2>/dev/null
    check "background child of a wedged script is stopped" alive stopped
else
    check "background child of a wedged script is stopped" stopped stopped
fi

# LLM_TEST_TIME_SCALE stretches ceilings; 0 disables them.
rc=0; LLM_TEST_TIME_SCALE=3 run_limited 1 sleep 1.5 || rc=$?
check "scale 3 lets a 1.5s command through a 1s ceiling" "$rc" 0
rc=0; LLM_TEST_TIME_SCALE=0 run_limited 1 sleep 1.5 || rc=$?
check "scale 0 disables the ceiling" "$rc" 0
rc=0; LLM_TEST_TIME_SCALE=0.5 run_limited 2 sleep 5 || rc=$?
check "scale 0.5 halves the ceiling" "$rc" 124

# timed records each item for recalibration.
LLM_TEST_TIMES="$WORK/times.tsv" timed unit sample 5 sleep 0.2
check "timed records stage, item and duration" \
    "$(awk -F'\t' '$1 == "unit" && $2 == "sample" && $3 >= 0.1 && $3 < 2 { print "ok" }' "$WORK/times.tsv")" ok

# macOS has no timeout(1): the perl fallback must also stop a wedged command.
if command -v perl >/dev/null 2>&1; then
    mkdir -p "$WORK/bin"
    for tool in perl awk sleep bash sh; do
        p=$(command -v "$tool") && ln -sf "$p" "$WORK/bin/$tool"
    done
    rc=0
    PATH="$WORK/bin" run_limited 1 sleep 30 || rc=$?
    check "perl fallback times out with 124" "$rc" 124
    rc=0
    PATH="$WORK/bin" run_limited 5 sh -c 'exit 4' || rc=$?
    check "perl fallback keeps a failing status" "$rc" 4
fi

# Minimal environments without timeout or perl fall back to python3.
mkdir -p "$WORK/bin-py"
for tool in python3 awk sleep bash sh; do
    p=$(command -v "$tool") && ln -sf "$p" "$WORK/bin-py/$tool"
done
rc=0
PATH="$WORK/bin-py" run_limited 1 sleep 30 || rc=$?
check "python3 fallback times out with 124" "$rc" 124
rc=0
PATH="$WORK/bin-py" run_limited 1 bash -c "sleep 30 & echo \$! > '$WORK/pychild'; wait" || rc=$?
sleep 0.3
if kill -0 "$(cat "$WORK/pychild")" 2>/dev/null; then
    kill "$(cat "$WORK/pychild")" 2>/dev/null
    check "python3 fallback stops background child" alive stopped
else
    check "python3 fallback stops background child" stopped stopped
fi
rc=0
PATH="$WORK/bin-py" run_limited 5 sh -c 'exit 4' || rc=$?
check "python3 fallback keeps a failing status" "$rc" 4

# Non-GNU timeout (such as BusyBox) is bypassed in favor of perl/python3.
mkdir -p "$WORK/bin-bb"
for tool in python3 perl awk sleep bash sh; do
    p=$(command -v "$tool" 2>/dev/null) && ln -sf "$p" "$WORK/bin-bb/$tool" || true
done
cat > "$WORK/bin-bb/timeout" <<'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "$WORK/bin-bb/timeout"
rc=0
PATH="$WORK/bin-bb" run_limited 1 sleep 30 || rc=$?
check "non-GNU timeout is bypassed" "$rc" 124

# Parallel worker pool saturates slots concurrently, works under set -u,
# and preserves exact exit codes.
POOL_SUM=0
POOL_SEEN=0
pool_cb() {
    POOL_SEEN=$((POOL_SEEN + 1))
    POOL_SUM=$((POOL_SUM + $2))
    rm -f "$1"
}
t0=$(llm_now)
set -u
llm_pool_init 4
llm_pool_spawn pool_cb "$WORK/p1" sh -c 'sleep 0.4; exit 0'
llm_pool_spawn pool_cb "$WORK/p2" sh -c 'sleep 0.4; exit 2'
llm_pool_spawn pool_cb "$WORK/p3" sh -c 'sleep 0.4; exit 3'
llm_pool_spawn pool_cb "$WORK/p4" sh -c 'sleep 0.4; exit 0'
llm_pool_drain pool_cb
set +u
took=$(llm_since "$t0")
check "parallel pool ran all 4 jobs concurrently" "$(awk -v t="$took" 'BEGIN { print (t < 1.3) }')" 1
check "parallel pool preserved exit codes" "$POOL_SEEN:$POOL_SUM" "4:5"
