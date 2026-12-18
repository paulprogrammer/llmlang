#!/usr/bin/env bash
# Downloads the pinned DuckDB C library into target/deps/libduckdb-<version>
# and writes a pkg-config file for it, so the duckdb component builds with
#
#   export PKG_CONFIG_PATH="$PWD/target/deps/libduckdb-2.0.1/lib/pkgconfig:$PKG_CONFIG_PATH"
#
# Linux distributions do not package libduckdb, and DuckDB's release ships no
# .pc file. The archive is verified against a pinned SHA-256 before use. The
# .pc adds an rpath, so binaries find libduckdb.so without LD_LIBRARY_PATH;
# for deployment, install libduckdb.so system-wide or ship it alongside.
set -euo pipefail
VERSION=2.0.1
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
if [ -n "${DUCKDB_PREFIX:-}" ]; then
    PREFIX="$DUCKDB_PREFIX"
elif [ -w "$ROOT" ]; then
    PREFIX="$ROOT/target/deps/libduckdb-$VERSION"
else
    PREFIX="${XDG_DATA_HOME:-$HOME/.local/share}/llmlang/libduckdb-$VERSION"
fi

IS_MUSL=0
if [ "$(uname -s)" = "Linux" ] && (ldd --version 2>&1 || true) | grep -qi musl; then
    IS_MUSL=1
fi

case "$(uname -s)-$(uname -m)-$IS_MUSL" in
    Linux-x86_64-1) ASSET=linux-amd64-musl; SHA=8c6309a332e9839e00eb766ea90e671b1e46b186a94f4aae69d3593ea16709a6; LIB=libduckdb.so ;;
    Linux-x86_64-0) ASSET=linux-amd64; SHA=e25502612fed533a243b61f23a2a574daad030e7e88906222a5f0ab30d06769e; LIB=libduckdb.so ;;
    Linux-aarch64-1) ASSET=linux-arm64-musl; SHA=229e78f13ba9ca71c75a537dc950b5908b492b18d0fdc1b894d308b28ea3cc75; LIB=libduckdb.so ;;
    Linux-aarch64-0) ASSET=linux-arm64; SHA=811e8b4d0226f5e531f583aadc798070ffb33b350e3823be563a2ebeb2c68593; LIB=libduckdb.so ;;
    Darwin-*-*) ASSET=osx-universal; SHA=9a4be5a2a31ad5bb8c92bf37f18d59b9c10a79b392d7848cabd6eb2e05837449; LIB=libduckdb.dylib ;;
    *) echo "fetch_libduckdb: unsupported platform $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

if [ -f "$PREFIX/lib/$LIB" ] && [ -f "$PREFIX/lib/pkgconfig/duckdb.pc" ] && [ "$(cat "$PREFIX/.asset" 2>/dev/null || true)" = "$ASSET" ]; then
    echo "$PREFIX/lib/pkgconfig"
    exit 0
fi

DL=$(mktemp -d)
trap 'rm -rf "$DL"' EXIT
URL="https://github.com/duckdb/duckdb/releases/download/v$VERSION/duckdb-shared-libs-$ASSET.tar.gz"
curl -fsSL -o "$DL/libduckdb.tar.gz" "$URL"
GOT=$( (sha256sum "$DL/libduckdb.tar.gz" 2>/dev/null || shasum -a 256 "$DL/libduckdb.tar.gz") | cut -d' ' -f1)
if [ "$GOT" != "$SHA" ]; then
    echo "fetch_libduckdb: checksum mismatch for $URL (got $GOT)" >&2
    exit 1
fi
mkdir -p "$DL/x" "$PREFIX/include" "$PREFIX/lib/pkgconfig"
tar -xzf "$DL/libduckdb.tar.gz" -C "$DL/x"
cp "$DL/x/duckdb.h" "$PREFIX/include/"
cp "$DL/x/$LIB" "$PREFIX/lib/"
cat > "$PREFIX/lib/pkgconfig/duckdb.pc" <<PC
prefix=$PREFIX
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: duckdb
Description: DuckDB C API (official release $VERSION)
Version: $VERSION
Cflags: -I\${includedir}
Libs: -L\${libdir} -Wl,-rpath,\${libdir} -lduckdb
PC
printf '%s\n' "$ASSET" > "$PREFIX/.asset"
echo "$PREFIX/lib/pkgconfig"
