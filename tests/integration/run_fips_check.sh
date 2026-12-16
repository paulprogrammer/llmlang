#!/usr/bin/env bash
# FIPS-capable check (COMPONENTS_CAPABILITY_MAP.md, "FIPS-Capable"): runs
# the suites whose servers do cryptography (jose, store with store_gcs, pg,
# e2e_payables) with OpenSSL's FIPS provider as the only source of
# algorithms. Test fixtures that play external parties (identity providers,
# GCS, the certificate authority) keep the default provider.
#
# Needs a platform that ships the FIPS provider; prints [SKIP] otherwise.
# This proves "FIPS-capable" (approved algorithms only, through the
# provider); it says nothing about a validated module or operating
# environment.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

# The system openssl, not a Homebrew or linuxbrew one: the provider module
# must match the libcrypto the binaries load.
OPENSSL=${OPENSSL:-/usr/bin/openssl}
MODDIR=$("$OPENSSL" version -m 2>/dev/null | sed -n 's/^MODULESDIR: "\(.*\)"$/\1/p')
if [ -z "$MODDIR" ] || [ ! -f "$MODDIR/fips.so" ]; then
    echo "[SKIP] fips (no FIPS provider module for $OPENSSL)"
    exit 0
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
# Upstream OpenSSL needs a module configuration from fipsinstall. RHEL and
# Fedora builds refuse fipsinstall and configure the module themselves.
FIPS_SECT=$'[fips_sect]\nactivate = 1'
if "$OPENSSL" fipsinstall -module "$MODDIR/fips.so" -out "$WORK/fipsmodule.cnf" >/dev/null 2>&1; then
    FIPS_SECT=".include $WORK/fipsmodule.cnf"
fi
cat > "$WORK/openssl.cnf" <<CNF
openssl_conf = openssl_init

$FIPS_SECT

[openssl_init]
providers = provider_sect
alg_section = algorithm_sect

[provider_sect]
fips = fips_sect
base = base_sect

[base_sect]
activate = 1

[algorithm_sect]
default_properties = fips=yes
CNF

# The check is only meaningful if the configuration actually restricts
# algorithms: MD5 must be refused and SHA-256 must work.
if printf x | OPENSSL_CONF="$WORK/openssl.cnf" "$OPENSSL" dgst -md5 >/dev/null 2>&1; then
    echo "[FAIL] fips (MD5 still available: the FIPS-only configuration did not take effect)"
    exit 1
fi
if ! printf x | OPENSSL_CONF="$WORK/openssl.cnf" "$OPENSSL" dgst -sha256 >/dev/null 2>&1; then
    echo "[FAIL] fips (SHA-256 unavailable: the FIPS provider did not load)"
    exit 1
fi

# Fixture helpers call `openssl`; make sure it is the system one.
export PATH="$(dirname "$OPENSSL"):$PATH"
LLM_SUITES=jose,store,pg,e2e_payables LLM_TEST_OPENSSL_CONF="$WORK/openssl.cnf" \
    tests/integration/run_integration.sh | sed 's/^\[\(PASS\|FAIL\|SKIP\)\] /[\1] fips:/'
