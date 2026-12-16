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
# LLM_TEST_TIME_SCALE. Exit 124 means it hit the ceiling. Uses timeout(1),
# gtimeout (Homebrew coreutils) or perl's alarm (macOS ships no timeout).
run_limited() {
    local secs="$1"
    shift
    local scale="${LLM_TEST_TIME_SCALE:-1}"
    if [ "$scale" = "0" ]; then
        "$@"
        return
    fi
    secs=$(awk -v s="$secs" -v k="$scale" 'BEGIN { v = s * k; printf "%d", (v < 1 ? 1 : v + 0.999) }')
    local rc=0
    if command -v timeout >/dev/null 2>&1; then
        timeout "$secs" "$@" || rc=$?
    elif command -v gtimeout >/dev/null 2>&1; then
        gtimeout "$secs" "$@" || rc=$?
    else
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
