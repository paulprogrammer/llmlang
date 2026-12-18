# Shared by llm-test and tests/integration/run_integration.sh: per-stage
# elapsed time and per-item ceilings.
#
# Ceilings are about 3x the slowest run observed for their category (see
# the table in llm-test), so a wedged program fails in seconds or minutes
# instead of sitting out a generous fixed limit.
#
# LLM_TEST_TIME_SCALE=N   multiply every ceiling by N (slow CI runners,
#                         loaded machines); 0 disables ceilings.
# LLM_TEST_TIMES=FILE     append "stage<TAB>item<TAB>seconds" per item, for
#                         recalibrating the ceilings.

# Seconds since the epoch, with milliseconds where the shell offers them
# (bash 5 EPOCHREALTIME; macOS bash 3.2 falls back to whole seconds).
llm_now() {
    if [ -n "${EPOCHREALTIME:-}" ]; then
        echo "${EPOCHREALTIME/,/.}"
    elif command -v perl >/dev/null 2>&1; then
        perl -MTime::HiRes=time -e 'printf "%.3f\n", time'
    else
        date +%s
    fi
}

# Elapsed seconds since a llm_now reading, one decimal.
llm_since() {
    awk -v a="$1" -v b="$(llm_now)" 'BEGIN { printf "%.1f", b - a }'
}

# run_limited SECONDS COMMAND...: runs COMMAND with a ceiling of SECONDS x
# LLM_TEST_TIME_SCALE. Exit 124 means it hit the ceiling. Uses GNU timeout(1),
# gtimeout (Homebrew coreutils), perl, or python3 (BusyBox timeout does not
# signal process groups or exit 124).
_LLM_TIMEOUT_CHECKED=""
_LLM_TIMEOUT_IS_GNU=1
_llm_is_gnu_timeout() {
    local bin="$1" ver
    if [ "$_LLM_TIMEOUT_CHECKED" != "$bin" ]; then
        _LLM_TIMEOUT_CHECKED="$bin"
        ver=$("$bin" --version 2>/dev/null || true)
        case "$ver" in
            *GNU*|*gnu*) _LLM_TIMEOUT_IS_GNU=0 ;;
            *) _LLM_TIMEOUT_IS_GNU=1 ;;
        esac
    fi
    return "$_LLM_TIMEOUT_IS_GNU"
}

run_limited() {
    local secs="$1"
    shift
    local scale="${LLM_TEST_TIME_SCALE:-1}"
    if [ "$scale" = "0" ]; then
        "$@"
        return
    fi
    secs=$(awk -v s="$secs" -v k="$scale" 'BEGIN { v = s * k; printf "%d", (v < 1 ? 1 : v + 0.999) }')
    local rc=0 tbin=""
    if tbin=$(command -v timeout 2>/dev/null) && _llm_is_gnu_timeout "$tbin"; then
        "$tbin" "$secs" "$@" || rc=$?
    elif command -v gtimeout >/dev/null 2>&1; then
        gtimeout "$secs" "$@" || rc=$?
    elif command -v perl >/dev/null 2>&1; then
        perl -e '
            my $secs = shift;
            my $pid = fork();
            die "fork: $!" unless defined $pid;
            if ($pid == 0) {
                setpgrp(0, 0);
                exec @ARGV or die "exec: $!";
            }
            local $SIG{ALRM} = sub {
                kill TERM => -$pid;
                select(undef, undef, undef, 0.2);
                kill KILL => -$pid;
                exit 124;
            };
            alarm $secs;
            waitpid($pid, 0);
            alarm 0;
            exit($? & 127 ? 128 + ($? & 127) : $? >> 8);
        ' "$secs" "$@" || rc=$?
    else
        python3 -c '
import os, signal, subprocess, sys, time
secs = int(sys.argv[1])
try:
    p = subprocess.Popen(sys.argv[2:], start_new_session=True)
except FileNotFoundError:
    sys.exit(127)
try:
    rc = p.wait(timeout=secs)
except subprocess.TimeoutExpired:
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(p.pid, sig)
        except OSError:
            pass
        if sig == signal.SIGTERM:
            time.sleep(0.2)
    try:
        p.wait(timeout=1)
    except subprocess.TimeoutExpired:
        pass
    sys.exit(124)
sys.exit(128 - rc if rc < 0 else rc)
' "$secs" "$@" || rc=$?
    fi
    return $rc
}

# Records one item's duration when LLM_TEST_TIMES is set.
llm_record() {
    [ -n "${LLM_TEST_TIMES:-}" ] && printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$LLM_TEST_TIMES"
    return 0
}

# timed STAGE ITEM SECONDS COMMAND...: run_limited plus llm_record.
timed() {
    local stage="$1" item="$2" secs="$3"
    shift 3
    local t0 rc=0
    t0=$(llm_now)
    run_limited "$secs" "$@" || rc=$?
    llm_record "$stage" "$item" "$(llm_since "$t0")"
    return $rc
}

# Stage timers: llm_stage NAME starts one (ending the previous);
# llm_stage_report prints every stage's elapsed time.
LLM_STAGE_NAMES=()
LLM_STAGE_SECS=()
LLM_STAGE_CUR=""
LLM_STAGE_T0=""
llm_stage() {
    if [ -n "$LLM_STAGE_CUR" ]; then
        local e
        e=$(llm_since "$LLM_STAGE_T0")
        LLM_STAGE_NAMES+=("$LLM_STAGE_CUR")
        LLM_STAGE_SECS+=("$e")
        echo "    [time] $LLM_STAGE_CUR: ${e}s"
    fi
    LLM_STAGE_CUR="$1"
    LLM_STAGE_T0=$(llm_now)
}
llm_stage_report() {
    llm_stage ""
    echo "Stage times:"
    local i
    for ((i = 0; i < ${#LLM_STAGE_NAMES[@]}; i++)); do
        printf '  %-28s %8ss\n' "${LLM_STAGE_NAMES[$i]}" "${LLM_STAGE_SECS[$i]}"
    done
}

# Default worker count: all online CPUs (override with LLM_TEST_JOBS=N).
llm_default_jobs() {
    if [ -n "${LLM_TEST_JOBS:-}" ]; then
        echo "$LLM_TEST_JOBS"
        return
    fi
    local n=""
    if command -v nproc >/dev/null 2>&1; then
        n="$(nproc 2>/dev/null || true)"
    elif command -v sysctl >/dev/null 2>&1; then
        n="$(sysctl -n hw.ncpu 2>/dev/null || true)"
    elif command -v getconf >/dev/null 2>&1; then
        n="$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)"
    fi
    case "$n" in
        ''|*[!0-9]*|0) echo 4 ;;
        *) echo "$n" ;;
    esac
}

# Portable parallel worker pool (bash 3.2+ compatible: macOS, Linux, Alpine).
# Each spawned job writes combined output to OUT_FILE and its exit status
# atomically to OUT_FILE.rc; the parent invokes ON_DONE_FN OUT_FILE RC as each
# job finishes, preventing interleaved lines while keeping parent counters exact.
LLM_POOL_MAX=1
LLM_POOL_PIDS=()
LLM_POOL_OUTS=()
LLM_POOL_HAS_WAIT_N=0
if [ "${BASH_VERSINFO[0]:-0}" -gt 4 ] || { [ "${BASH_VERSINFO[0]:-0}" -eq 4 ] && [ "${BASH_VERSINFO[1]:-0}" -ge 3 ]; }; then
    LLM_POOL_HAS_WAIT_N=1
fi

llm_pool_print_file() {
    [ -s "$1" ] && cat "$1"
    rm -f "$1"
}

llm_pool_init() {
    LLM_POOL_MAX="${1:-$(llm_default_jobs)}"
    case "$LLM_POOL_MAX" in ''|*[!0-9]*|0) LLM_POOL_MAX=1 ;; esac
    LLM_POOL_PIDS=()
    LLM_POOL_OUTS=()
}

llm_pool_reap_ready() {
    local cb="${1:-llm_pool_print_file}"
    local next_pids=() next_outs=()
    local reaped=0 i pid out rc
    for ((i = 0; i < ${#LLM_POOL_PIDS[@]}; i++)); do
        pid="${LLM_POOL_PIDS[$i]}"
        out="${LLM_POOL_OUTS[$i]}"
        if [ -f "$out.rc" ] || ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid" 2>/dev/null || true
            if [ -f "$out.rc" ]; then
                rc="$(cat "$out.rc")"
                rm -f "$out.rc"
            else
                rc=1
            fi
            "$cb" "$out" "$rc"
            reaped=1
        else
            next_pids+=("$pid")
            next_outs+=("$out")
        fi
    done
    LLM_POOL_PIDS=(${next_pids[@]+"${next_pids[@]}"})
    LLM_POOL_OUTS=(${next_outs[@]+"${next_outs[@]}"})
    [ "$reaped" = "1" ]
}

llm_pool_wait_one() {
    local cb="${1:-llm_pool_print_file}"
    while [ "${#LLM_POOL_PIDS[@]}" -gt 0 ]; do
        if llm_pool_reap_ready "$cb"; then
            return 0
        fi
        if [ "$LLM_POOL_HAS_WAIT_N" = "1" ]; then
            wait -n 2>/dev/null || true
        else
            sleep 0.05
        fi
    done
}

# llm_pool_spawn ON_DONE_FN OUT_FILE COMMAND [ARGS...]
llm_pool_spawn() {
    local cb="$1" out="$2"
    shift 2
    while [ "${#LLM_POOL_PIDS[@]}" -ge "$LLM_POOL_MAX" ]; do
        llm_pool_wait_one "$cb"
    done
    rm -f "$out" "$out.rc" "$out.rc.tmp"
    (
        rc=0
        "$@" > "$out" 2>&1 || rc=$?
        printf '%s\n' "$rc" > "$out.rc.tmp"
        mv -f "$out.rc.tmp" "$out.rc"
        exit "$rc"
    ) &
    LLM_POOL_PIDS+=("$!")
    LLM_POOL_OUTS+=("$out")
}

llm_pool_drain() {
    local cb="${1:-llm_pool_print_file}"
    while [ "${#LLM_POOL_PIDS[@]}" -gt 0 ]; do
        llm_pool_wait_one "$cb"
    done
}
