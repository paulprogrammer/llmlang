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
# Suites build first (in parallel for llmlang/clang; any cold Rust component
# archive serializes cleanly under llm-clang's flock without competing against
# rust_component_units), then all test drivers run in parallel longest-first
# (LPT) up to LLM_TEST_JOBS (default: all online CPUs; 1 = serial).
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
mkdir -p target/integration
. "$ROOT/tests/lib/timing.sh"

# Generous ceiling for cold builds where several distinct Rust feature-set
# archives queue behind llm-clang's cargo lock; warm links finish in < 1 s.
T_SUITE_BUILD=180
# Driver ceilings per suite (calibrated for parallel CPU-saturated runs;
# pg and e2e_payables include starting Postgres).
suite_ceiling() {
    case "$1" in
        http_server) echo 70 ;;
        jose) echo 40 ;;
        oauth) echo 40 ;;
        multipart) echo 25 ;;
        store) echo 65 ;;
        guards) echo 20 ;;
        pg) echo 90 ;;
        e2e_payables) echo 75 ;;
        duckdb) echo 75 ;;
        redis) echo 45 ;;
        mongodb) echo 45 ;;
        driver_plugin) echo 45 ;;
        rust_component_units) echo 180 ;;
        *) echo 600 ;;
    esac
}

wanted() {
    [ -z "${LLM_SUITES:-}" ] || [[ ",$LLM_SUITES," == *",$1,"* ]]
}

build_suite_body() {
    local name="$1" src="$2"
    local prefix="" bin="target/integration/$name" stage=suite
    if [ "${LLM_SANITIZE:-0}" = "1" ]; then
        prefix="san-"
        bin="target/integration/san-$name"
        stage=san_suite
    fi
    local build_log="target/integration/${prefix}${name}.build.log"
    if ! timed "${stage}_build" "$name" "$T_SUITE_BUILD" ./llm-clang "$src" -I lib -o "$bin" > "$build_log" 2>&1; then
        echo "[FAIL] $name (build failed or timed out after ${T_SUITE_BUILD}s x ${LLM_TEST_TIME_SCALE:-1}, see $build_log)"
        grep -E "error:|Undefined symbols" "$build_log" | head -6 || true
        return 1
    fi
    return 0
}

run_driver_body() {
    local name="$1" bin_var="$2" driver="$3"
    local prefix="" bin="target/integration/$name" san_env=() san_dir="" stage=suite
    if [ "${LLM_SANITIZE:-0}" = "1" ]; then
        prefix="san-"
        bin="target/integration/san-$name"
        san_dir="target/integration/san-reports/$name"
        rm -rf "$san_dir"
        mkdir -p "$san_dir"
        # Reports go to files: server stderr is captured by the drivers.
        local leaks=0
        [ "$(uname -s)" = "Linux" ] && leaks=1 # LeakSanitizer is Linux-only
        san_env=("ASAN_OPTIONS=detect_leaks=$leaks:log_path=$ROOT/$san_dir/asan"
                 "UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1:log_path=$ROOT/$san_dir/ubsan")
        stage=san_suite
    fi
    local run_log="target/integration/${prefix}${name}.log"
    local conf=()
    [ -n "${LLM_TEST_OPENSSL_CONF:-}" ] && conf=("OPENSSL_CONF=$LLM_TEST_OPENSSL_CONF")
    local lim t0 rc=0 took
    lim=$(suite_ceiling "$name")
    t0=$(llm_now)
    run_limited "$lim" env ${conf[@]+"${conf[@]}"} ${san_env[@]+"${san_env[@]}"} "$bin_var=$bin" python3 -W ignore "$driver" > "$run_log" 2>&1 || rc=$?
    took=$(llm_since "$t0")
    llm_record "$stage" "$name" "$took"
    if [ $rc -eq 0 ]; then
        local n
        if [ -n "$san_dir" ] && [ -n "$(ls -A "$san_dir")" ]; then
            echo "[FAIL] $name (sanitizer reports in $san_dir)"
            grep -hE "ERROR: |runtime error:|SUMMARY:" "$san_dir"/* | head -6
            return
        fi
        n=$(grep -Eo "^Ran [0-9]+ tests" "$run_log" | grep -Eo "[0-9]+")
        if [ "$n" = "0" ] && grep -q "skipped" "$run_log"; then
            echo "[SKIP] $name ($(grep -Eo "SkipTest: .*|skipped '[^']*'" "$run_log" | head -1))"
            return
        fi
        echo "[PASS] $name ($n tests, ${took}s)"
    elif [ $rc -eq 124 ]; then
        echo "[FAIL] $name (timed out after ${lim}s x ${LLM_TEST_TIME_SCALE:-1}; see $run_log)"
    else
        echo "[FAIL] $name (see $run_log)"
        grep -E "^(FAIL|ERROR|AssertionError|TimeoutError|KeyError):" "$run_log" | head -10
    fi
}

run_rust_units_body() {
    local lim t0 rc=0 took n
    lim=$(suite_ceiling rust_component_units)
    t0=$(llm_now)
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
}

OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/llm-int.XXXXXX")"
trap 'rm -rf "$OUT_DIR"' EXIT

# DuckDB pkg-config auto-discovery (fetched via lib/duckdb/fetch_libduckdb.sh).
DUCK_PC="$ROOT/target/deps/libduckdb-2.0.1/lib/pkgconfig"
if ! pkg-config --exists duckdb 2>/dev/null && [ -f "$DUCK_PC/duckdb.pc" ]; then
    export PKG_CONFIG_PATH="$DUCK_PC${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
fi

# Collect enabled suites in LPT order (longest first).
S_NAMES=() S_SRCS=() S_VARS=() S_DRIVERS=()
queue_suite() {
    wanted "$1" || return 0
    S_NAMES+=("$1")
    S_SRCS+=("$2")
    S_VARS+=("$3")
    S_DRIVERS+=("$4")
}

if pkg-config --exists openssl 2>/dev/null; then
    queue_suite pg tests/integration/pg/ap_ledger.llm AP_LEDGER_BIN tests/integration/test_pg.py
else
    wanted pg && echo "[SKIP] pg (OpenSSL development files not found by pkg-config; install libssl-dev or set PKG_CONFIG_PATH)"
fi
if pkg-config --exists openssl 2>/dev/null; then
    queue_suite oauth tests/integration/oauth/oauth_app.llm OAUTH_API_BIN tests/integration/test_oauth.py
    queue_suite redis tests/integration/redis/kv_app.llm KV_APP_BIN tests/integration/test_redis.py
    queue_suite mongodb tests/integration/mongodb/doc_app.llm DOC_APP_BIN tests/integration/test_mongodb.py
else
    wanted oauth && echo "[SKIP] oauth (needs OpenSSL development files)"
    wanted redis && echo "[SKIP] redis (needs OpenSSL development files)"
    wanted mongodb && echo "[SKIP] mongodb (needs OpenSSL development files)"
fi
queue_suite http_server tests/integration/http/orders_api.llm ORDERS_API_BIN tests/integration/test_http_server.py
if pkg-config --exists openssl 2>/dev/null; then
    queue_suite e2e_payables tests/integration/e2e/payables.llm PAYABLES_BIN tests/integration/test_e2e_payables.py
else
    wanted e2e_payables && echo "[SKIP] e2e_payables (needs pg)"
fi
queue_suite store tests/integration/store/invoice_archive.llm INVOICE_APP_BIN tests/integration/test_store.py
if pkg-config --exists duckdb 2>/dev/null; then
    queue_suite duckdb tests/integration/duckdb/spend_analytics.llm SPEND_APP_BIN tests/integration/test_duckdb.py
else
    wanted duckdb && echo "[SKIP] duckdb (libduckdb not found; run lib/duckdb/fetch_libduckdb.sh)"
fi
queue_suite jose tests/integration/jose/approvals_api.llm APPROVALS_API_BIN tests/integration/test_jose.py
queue_suite multipart tests/integration/multipart/vendor_onboarding.llm VENDOR_APP_BIN tests/integration/test_multipart.py
queue_suite guards tests/integration/guards/expense_api.llm EXPENSE_API_BIN tests/integration/test_guards.py
queue_suite driver_plugin tests/integration/driver_plugin/driver_plugin_app.llm DRIVER_PLUGIN_BIN tests/integration/test_driver_plugin.py

# Phase 1: build all wanted suite binaries in parallel (without competing
# against rust_component_units's cargo build).
BUILD_FAIL=""
on_build_done() {
    local out="$1" rc="$2"
    if [ "$rc" -ne 0 ]; then
        local base="$(basename "$out" .build.out)"
        BUILD_FAIL="$BUILD_FAIL $base "
        [ -s "$out" ] && cat "$out"
    fi
    rm -f "$out"
}

llm_pool_init
for ((i = 0; i < ${#S_NAMES[@]}; i++)); do
    llm_pool_spawn on_build_done "$OUT_DIR/${S_NAMES[$i]}.build.out" build_suite_body "${S_NAMES[$i]}" "${S_SRCS[$i]}"
done
llm_pool_drain on_build_done

# Phase 2: launch all built test drivers in parallel (LPT).
llm_pool_init
for ((i = 0; i < ${#S_NAMES[@]}; i++)); do
    name="${S_NAMES[$i]}"
    [[ "$BUILD_FAIL" == *" $name "* ]] && continue
    llm_pool_spawn llm_pool_print_file "$OUT_DIR/${name}.out" run_driver_body "$name" "${S_VARS[$i]}" "${S_DRIVERS[$i]}"
done
llm_pool_drain llm_pool_print_file

# Phase 3: Rust component workspace unit tests. Cargo already saturates all
# CPUs across crates (especially during cold LTO builds), so running it after
# the integration drivers prevents Cargo from starving latency-sensitive tests.
if wanted rust_component_units; then
    run_rust_units_body
fi
