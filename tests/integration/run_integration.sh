#!/usr/bin/env bash
# Builds each integration server and runs its Python driver. Prints one
# [PASS]/[FAIL] line per suite for llm-test. Suites needing external services
# (Postgres) skip with [SKIP] when the service is unavailable.
#
# LLM_SUITES=jose,pg     run only the named suites.
# LLM_TEST_OPENSSL_CONF  OpenSSL config for the test run (servers and
#                        drivers); builds never see it. Used by
#                        run_fips_check.sh.
# LLM_SANITIZE=1         build the servers with ASan + UBSan (llm-clang) and
#                        fail a suite whose servers wrote any sanitizer
#                        report, including at shutdown (LeakSanitizer).
# Each suite's build and driver run under a ceiling of about 3x the slowest
# run observed from a cold build, with a 15 s floor (tests/lib/timing.sh:
# LLM_TEST_TIME_SCALE, LLM_TEST_TIMES). Slowest observed, December 2026,
# plain or sanitized: build 6.7 s (store, cold Rust staticlib), pg 19.2 s,
# rust_component_units 16.6 s cold, store 13.3 s, the rest under 11 s.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
mkdir -p target/integration
. "$ROOT/tests/lib/timing.sh"

T_SUITE_BUILD=25
# Driver ceilings per suite; pg and e2e_payables include starting Postgres.
suite_ceiling() {
    case "$1" in
        http_server) echo 45 ;;
        jose) echo 25 ;;
        multipart) echo 15 ;;
        store) echo 40 ;;
        guards) echo 15 ;;
        pg) echo 60 ;;
        e2e_payables) echo 35 ;;
        duckdb) echo 35 ;;
        rust_component_units) echo 60 ;;
        *) echo 600 ;;
    esac
}

wanted() {
    [ -z "${LLM_SUITES:-}" ] || [[ ",$LLM_SUITES," == *",$1,"* ]]
}

run_suite() {
    local name="$1" src="$2" bin_var="$3" driver="$4"
    local bin="target/integration/$name"
    local san_env=() san_dir=""
    if [ "${LLM_SANITIZE:-0}" = "1" ]; then
        bin="target/integration/san-$name"
        san_dir="target/integration/san-reports/$name"
        rm -rf "$san_dir"
        mkdir -p "$san_dir"
        # Reports go to files: server stderr is captured by the drivers.
        local leaks=0
        [ "$(uname -s)" = "Linux" ] && leaks=1 # LeakSanitizer is Linux-only
        san_env=("ASAN_OPTIONS=detect_leaks=$leaks:log_path=$ROOT/$san_dir/asan"
                 "UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1:log_path=$ROOT/$san_dir/ubsan")
    fi
    wanted "$name" || return
    local stage=suite rc=0 t0 lim
    [ -n "$san_dir" ] && stage=san_suite
    if ! timed "${stage}_build" "$name" "$T_SUITE_BUILD" ./llm-clang "$src" -I lib -o "$bin" > "target/integration/$name.build.log" 2>&1; then
        echo "[FAIL] $name (build failed or timed out after ${T_SUITE_BUILD}s x ${LLM_TEST_TIME_SCALE:-1}, see target/integration/$name.build.log)"
        grep -E "error:|Undefined symbols" "target/integration/$name.build.log" | head -6 || true
        return
    fi
    local conf=()
    [ -n "${LLM_TEST_OPENSSL_CONF:-}" ] && conf=("OPENSSL_CONF=$LLM_TEST_OPENSSL_CONF")
    lim=$(suite_ceiling "$name")
    t0=$(llm_now)
    run_limited "$lim" env ${conf[@]+"${conf[@]}"} ${san_env[@]+"${san_env[@]}"} "$bin_var=$bin" python3 -W ignore "$driver" > "target/integration/$name.log" 2>&1 || rc=$?
    local took
    took=$(llm_since "$t0")
    llm_record "$stage" "$name" "$took"
    if [ $rc -eq 0 ]; then
        local n
        if [ -n "$san_dir" ] && [ -n "$(ls -A "$san_dir")" ]; then
            echo "[FAIL] $name (sanitizer reports in $san_dir)"
            grep -hE "ERROR: |runtime error:|SUMMARY:" "$san_dir"/* | head -6
            return
        fi
        n=$(grep -Eo "^Ran [0-9]+ tests" "target/integration/$name.log" | grep -Eo "[0-9]+")
        if [ "$n" = "0" ] && grep -q "skipped" "target/integration/$name.log"; then
            echo "[SKIP] $name ($(grep -Eo "SkipTest: .*|skipped '[^']*'" "target/integration/$name.log" | head -1))"
            return
        fi
        echo "[PASS] $name ($n tests, ${took}s)"
    elif [ $rc -eq 124 ]; then
        echo "[FAIL] $name (timed out after ${lim}s x ${LLM_TEST_TIME_SCALE:-1}; see target/integration/$name.log)"
    else
        echo "[FAIL] $name (see target/integration/$name.log)"
        grep -E "^(FAIL|ERROR):" "target/integration/$name.log" | head -10
    fi
}

run_suite http_server tests/integration/http/orders_api.llm ORDERS_API_BIN tests/integration/test_http_server.py
run_suite jose tests/integration/jose/approvals_api.llm APPROVALS_API_BIN tests/integration/test_jose.py
run_suite multipart tests/integration/multipart/vendor_onboarding.llm VENDOR_APP_BIN tests/integration/test_multipart.py
run_suite store tests/integration/store/invoice_archive.llm INVOICE_APP_BIN tests/integration/test_store.py
run_suite guards tests/integration/guards/expense_api.llm EXPENSE_API_BIN tests/integration/test_guards.py

# pg uses pure-Rust postgres-protocol + OpenSSL and needs a local Homebrew
# postgres on macOS (or podman/docker with postgres:17-alpine elsewhere) to
# run; the suite skips itself when no backend is available.
if pkg-config --exists openssl 2>/dev/null; then
    run_suite pg tests/integration/pg/ap_ledger.llm AP_LEDGER_BIN tests/integration/test_pg.py
    run_suite e2e_payables tests/integration/e2e/payables.llm PAYABLES_BIN tests/integration/test_e2e_payables.py
else
    wanted pg && echo "[SKIP] pg (OpenSSL development files not found by pkg-config; install libssl-dev or set PKG_CONFIG_PATH)"
    wanted e2e_payables && echo "[SKIP] e2e_payables (needs pg)"
fi

# duckdb needs libduckdb, which distributions do not package: run
# lib/duckdb/fetch_libduckdb.sh once (CI does). Its pkg-config directory is
# picked up automatically.
DUCK_PC="$ROOT/target/deps/libduckdb-2.0.1/lib/pkgconfig"
if ! pkg-config --exists duckdb 2>/dev/null && [ -f "$DUCK_PC/duckdb.pc" ]; then
    export PKG_CONFIG_PATH="$DUCK_PC${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
fi
if pkg-config --exists duckdb 2>/dev/null; then
    run_suite duckdb tests/integration/duckdb/spend_analytics.llm SPEND_APP_BIN tests/integration/test_duckdb.py
else
    wanted duckdb && echo "[SKIP] duckdb (libduckdb not found; run lib/duckdb/fetch_libduckdb.sh)"
fi

# Rust component unit tests (pure logic, linked against runtime stubs).
# Never under LLM_TEST_OPENSSL_CONF: they generate deliberately weak keys.
if wanted rust_component_units; then
    lim=$(suite_ceiling rust_component_units)
    t0=$(llm_now)
    rc=0
    run_limited "$lim" cargo test --release --quiet --manifest-path lib/Cargo.toml --workspace > target/integration/rust_units.log 2>&1 || rc=$?
    took=$(llm_since "$t0")
    llm_record suite rust_component_units "$took"
    if [ $rc -eq 0 ]; then
        n=$(grep -Eo "[0-9]+ passed" target/integration/rust_units.log | awk '{s+=$1} END {print s}')
        echo "[PASS] rust_component_units ($n tests, ${took}s)"
    elif [ $rc -eq 124 ]; then
        echo "[FAIL] rust_component_units (timed out after ${lim}s x ${LLM_TEST_TIME_SCALE:-1})"
    else
        echo "[FAIL] rust_component_units (see target/integration/rust_units.log)"
    fi
fi
