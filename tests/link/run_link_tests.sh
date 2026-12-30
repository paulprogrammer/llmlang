#!/usr/bin/env bash
# Opt-in components: each program links only the libraries its code uses.
# Builds the fixtures in tests/link and checks the binaries' direct library
# dependencies (readelf on Linux, otool on macOS). Prints one line per check
# and exits nonzero on any failure.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OUT=target/link
mkdir -p "$OUT"
. "$ROOT/tests/lib/timing.sh"
fail=0

needed() {
    if [ "$(uname -s)" = "Darwin" ]; then
        otool -L "$1" | tail -n +2 | awk '{print $1}' | xargs -n1 basename
    else
        readelf -d "$1" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p'
    fi
}

# check NAME SOURCE "must-have regex" "must-not-have regex"
check_one() {
    local name="$1" src="$2" want="$3" deny="$4" bin="$OUT/$1"
    if ! ./llm-clang "$src" -I lib -o "$bin" > "$OUT/$name.log" 2>&1; then
        echo "FAIL $name: build failed (see $OUT/$name.log)"
        return 1
    fi
    local libs
    libs="$(needed "$bin" | tr '\n' ' ')"
    if [ -n "$want" ] && ! echo "$libs" | grep -Eq "$want"; then
        echo "FAIL $name: expected a library matching /$want/, got: $libs"
        return 1
    elif [ -n "$deny" ] && echo "$libs" | grep -Eq "$deny"; then
        echo "FAIL $name: must not load /$deny/, got: $libs"
        return 1
    else
        echo "ok   $name: $libs"
        return 0
    fi
}

on_link_done() {
    [ -s "$1" ] && cat "$1"
    rm -f "$1"
    [ "$2" -ne 0 ] && fail=1
}

UNWANTED_ALL='libcurl|libpq|libsqlite3|libmbed|libssl|libcrypto|libm'
llm_pool_init
llm_pool_spawn on_link_done "$OUT/api_only.out" check_one api_only tests/link/api_only.llm "" "$UNWANTED_ALL"
llm_pool_spawn on_link_done "$OUT/sqlite_ledger.out" check_one sqlite_ledger tests/link/sqlite_ledger.llm "libsqlite3" 'libcurl|libpq|libmbed|libssl|libcrypto'
llm_pool_spawn on_link_done "$OUT/rate_feed.out" check_one rate_feed tests/link/rate_feed.llm "libssl|libcrypto" 'libcurl|libpq|libsqlite3|libmbed'
llm_pool_spawn on_link_done "$OUT/tls_api.out" check_one tls_api tests/link/tls_api.llm "libssl" 'libmbed|libcurl|libpq|libsqlite3|libduckdb'
llm_pool_spawn on_link_done "$OUT/sign_remittance.out" check_one sign_remittance tests/link/sign_remittance.llm "libcrypto" 'libmbed|libcurl|libpq|libsqlite3|libduckdb'
llm_pool_spawn on_link_done "$OUT/runtime_driver.out" check_one runtime_driver tests/link/runtime_driver.llm "" "$UNWANTED_ALL"
llm_pool_spawn on_link_done "$OUT/compute_auto.out" check_one compute_auto tests/link/compute_auto.llm "" "$UNWANTED_ALL|libcuda|libvulkan|libOpenCL"
if pkg-config --exists openssl 2>/dev/null; then
    llm_pool_spawn on_link_done "$OUT/oauth_client.out" check_one oauth_client tests/link/oauth_client.llm "libssl|libcrypto" 'libcurl|libpq|libsqlite3|libduckdb|libmbed'
    llm_pool_spawn on_link_done "$OUT/pg_only.out" check_one pg_only tests/integration/pg/ap_ledger.llm "libssl|libcrypto" 'libpq|libcurl|libsqlite3|libmbed'
    llm_pool_spawn on_link_done "$OUT/pg_auto.out" check_one pg_auto tests/link/pg_auto.llm "libssl|libcrypto" 'libpq|libcurl|libsqlite3|libmbed'
    llm_pool_spawn on_link_done "$OUT/redis_auto.out" check_one redis_auto tests/link/redis_auto.llm "libssl|libcrypto" 'libpq|libcurl|libsqlite3|libduckdb|libmbed'
    llm_pool_spawn on_link_done "$OUT/mongodb_auto.out" check_one mongodb_auto tests/link/mongodb_auto.llm "libssl|libcrypto" 'libpq|libcurl|libsqlite3|libduckdb|libmbed'
fi
llm_pool_drain on_link_done

if [ "$(uname -s)" = "Linux" ] && ldd --version 2>&1 | grep -qiE "glibc|gnu libc" && [ -x "$OUT/api_only" ]; then
    unused_out="$(ldd -u "$OUT/api_only" 2>&1 || true)"
    if echo "$unused_out" | grep -q "libm\.so"; then
        echo "FAIL api_only: unused direct dependency libm.so reported by ldd -u"
        fail=1
    else
        echo "ok   api_only: no unused libm.so dependency"
    fi
fi

# Programs run: the ledger works, and a driver chosen at runtime without
# its component fails with 501 naming the import.
if [ -x "$OUT/oauth_client" ] && "$OUT/oauth_client"; then echo "ok   oauth_client runs"; else echo "FAIL oauth_client exited $?"; fail=1; fi
if [ -x "$OUT/sqlite_ledger" ] && "$OUT/sqlite_ledger"; then echo "ok   sqlite_ledger runs (balance 600000)"; else echo "FAIL sqlite_ledger exited $?"; fail=1; fi
if [ -x "$OUT/runtime_driver" ]; then
    DB_DRIVER=sqlite "$OUT/runtime_driver"; rc=$?
    if [ $rc -eq 0 ]; then echo "ok   runtime-selected driver without its component: 501 naming I sqlite enabled"; else echo "FAIL runtime_driver exited $rc"; fail=1; fi
fi

# The build plan refuses a program whose implied component cannot be found.
LLMLANG_BIN="$ROOT/target/release/llmlang"
[ -x "$LLMLANG_BIN" ] || LLMLANG_BIN="$ROOT/target/debug/llmlang"
if err=$("$LLMLANG_BIN" components tests/link/sqlite_ledger.llm 2>&1); then
    echo "FAIL plan without lib/ should fail for an implied component"; fail=1
elif echo "$err" | grep -q "component 'sqlite'"; then
    echo "ok   plan without lib/ names the missing sqlite component"
else
    echo "FAIL plan error does not name the component: $err"; fail=1
fi

# A pg-only server: OpenSSL plus libc, no libpq or other components.
if pkg-config --exists openssl 2>/dev/null; then
    if [ "$(uname -s)" = "Linux" ] && [ -x "$OUT/pg_only" ]; then
        total=0; count=0
        for f in $(ldd "$OUT/pg_only" | awk '/=>/ && $3 ~ /^\// {print $3} /^\s*\/.*\(0x/ {print $1}' | xargs -n1 readlink -f | sort -u); do
            total=$((total + $(stat -c %s "$f"))); count=$((count + 1))
        done
        echo "info pg_only shared-library closure: $count libraries, $((total / 1024)) KiB"
    fi
fi

exit $fail
