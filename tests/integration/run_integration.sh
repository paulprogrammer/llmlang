#!/usr/bin/env bash
# Builds each integration server and runs its Python driver. Prints one
# [PASS]/[FAIL] line per suite for llm-test. Suites needing external services
# (Postgres) skip with [SKIP] when the service is unavailable.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
mkdir -p target/integration

run_suite() {
    local name="$1" src="$2" bin_var="$3" driver="$4"
    local bin="target/integration/$name"
    if ! ./llm-clang "$src" -I lib -o "$bin" > "target/integration/$name.build.log" 2>&1; then
        echo "[FAIL] $name (build failed, see target/integration/$name.build.log)"
        return
    fi
    if env "$bin_var=$bin" timeout 600 python3 -W ignore "$driver" > "target/integration/$name.log" 2>&1; then
        local n
        n=$(grep -Eo "^Ran [0-9]+ tests" "target/integration/$name.log" | grep -Eo "[0-9]+")
        if [ "$n" = "0" ] && grep -q "skipped" "target/integration/$name.log"; then
            echo "[SKIP] $name ($(grep -Eo "SkipTest: .*|skipped '[^']*'" "target/integration/$name.log" | head -1))"
            return
        fi
        echo "[PASS] $name ($n tests)"
    else
        echo "[FAIL] $name (see target/integration/$name.log)"
        grep -E "^(FAIL|ERROR):" "target/integration/$name.log" | head -10
    fi
}

run_suite http_server tests/integration/http/orders_api.llm ORDERS_API_BIN tests/integration/test_http_server.py
run_suite jose tests/integration/jose/approvals_api.llm APPROVALS_API_BIN tests/integration/test_jose.py
run_suite multipart tests/integration/multipart/vendor_onboarding.llm VENDOR_APP_BIN tests/integration/test_multipart.py
run_suite store tests/integration/store/invoice_archive.llm INVOICE_APP_BIN tests/integration/test_store.py

# pg needs libpq headers to build and podman/docker with postgres:17-alpine to
# run; the suite skips itself when no container runtime is available.
if pkg-config --exists libpq 2>/dev/null; then
    run_suite pg tests/integration/pg/ap_ledger.llm AP_LEDGER_BIN tests/integration/test_pg.py
    run_suite e2e_payables tests/integration/e2e/payables.llm PAYABLES_BIN tests/integration/test_e2e_payables.py
else
    echo "[SKIP] pg (libpq development files not found by pkg-config; install libpq-dev or set PKG_CONFIG_PATH)"
    echo "[SKIP] e2e_payables (needs pg)"
fi

# Rust component unit tests (pure logic, linked against runtime stubs).
if cargo test --release --quiet --manifest-path lib/Cargo.toml --workspace > target/integration/rust_units.log 2>&1; then
    n=$(grep -Eo "[0-9]+ passed" target/integration/rust_units.log | awk '{s+=$1} END {print s}')
    echo "[PASS] rust_component_units ($n tests)"
else
    echo "[FAIL] rust_component_units (see target/integration/rust_units.log)"
fi
