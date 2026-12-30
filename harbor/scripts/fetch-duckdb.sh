#!/usr/bin/env bash
#
# fetch-duckdb.sh — put a DuckDB engine and its CLI into ~/.duckdb/cli/2.0.1/
#
# harbor carries no engine; this fetches one for it to load, beside the
# duckdb CLI of the same build, which the test suites build fixtures and read
# oracles with. Override DUCKDB_PLATFORM to fetch for another machine, DEST
# to install elsewhere.
#
# The engine is the DuckDB release harbor binds, taken from DuckDB's own
# GitHub release: `duckdb-shared-libs-<plat>.tar.gz` (the library and its
# headers) and `duckdb-cli-<plat>.tar.gz`, each checked against the SHA-256
# recorded below, so the library and the CLI are one build and an archive
# that changed under its name is refused. Moving to another DuckDB release
# is a change to `version` and the table, together with the bindings
# (scripts/gen-v2-ffi.rb) and the loader's gate.

set -euo pipefail

version=v2.0.1
dest=${DEST:-$HOME/.duckdb/cli/2.0.1}

# SHA-256 of each archive of $version, as GitHub reports the release's assets.
checksum() {
  case "$1" in
    duckdb-shared-libs-osx-arm64.tar.gz)      echo d71e4800350f1135bc3f80a2e5cbcc01e199ca03759edf5a376db308b514b341 ;;
    duckdb-shared-libs-osx-universal.tar.gz)  echo 9a4be5a2a31ad5bb8c92bf37f18d59b9c10a79b392d7848cabd6eb2e05837449 ;;
    duckdb-shared-libs-linux-amd64.tar.gz)    echo e25502612fed533a243b61f23a2a574daad030e7e88906222a5f0ab30d06769e ;;
    duckdb-shared-libs-linux-arm64.tar.gz)    echo 811e8b4d0226f5e531f583aadc798070ffb33b350e3823be563a2ebeb2c68593 ;;
    duckdb-shared-libs-windows-amd64.tar.gz)  echo d51f23831423b82418ee1d5bae324484f9fbe4a2c2424fa5b6be3392453c62ce ;;
    duckdb-shared-libs-windows-arm64.tar.gz)  echo 8b5a2b23f78f96bcf8b22204629f02f6b49e08383717338c6b5f951874d1f09e ;;
    duckdb-cli-osx-arm64.tar.gz)              echo 7809dc1ea9215db53f76bdd539e38186c2310b6a3b5800581bf65876048556aa ;;
    duckdb-cli-osx-universal.tar.gz)          echo 9d6ea079e8c3b5698f559fc64e7e5e43dd21a51e8a618b29b18de4716299ca40 ;;
    duckdb-cli-linux-amd64.tar.gz)            echo b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca ;;
    duckdb-cli-linux-arm64.tar.gz)            echo 84e37891fcc45c887e30220f51a4914995cd8174139e87f8efd311ac83c956a7 ;;
    duckdb-cli-windows-amd64.tar.gz)          echo 8e40d1e9c53dfd70dd671c1f886506211bd054272e7eed35e8aa979ad7bcc9b7 ;;
    duckdb-cli-windows-arm64.tar.gz)          echo 7187649c2f9c17a3a555c177a65b98bfda5298bb75bd5302501899146346ea67 ;;
  esac
}

duck_plat=${DUCKDB_PLATFORM:-}
if [ -z "$duck_plat" ]; then
  case "$(uname -s)/$(uname -m)" in
    Darwin/arm64)              duck_plat=osx-arm64   ;;
    Darwin/*)                  duck_plat=osx-universal ;;
    Linux/x86_64)              duck_plat=linux-amd64 ;;
    Linux/aarch64|Linux/arm64) duck_plat=linux-arm64 ;;
    MINGW*/*86_64|MSYS*/*86_64) duck_plat=windows-amd64 ;;
    MINGW*/aarch64|MSYS*/aarch64|MINGW*/arm64|MSYS*/arm64) duck_plat=windows-arm64 ;;
    *) echo "fetch-duckdb: unsupported platform $(uname -s)/$(uname -m)" >&2; exit 2 ;;
  esac
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/fetch-duckdb.XXXXXX")
trap 'rm -rf "$work"' EXIT
say()  { printf '  %s\n' "$*"; }
fail() { echo "fetch-duckdb: $*" >&2; exit 1; }
# --retry: a transient 5xx or timeout from a CDN is not worth a failed job.
# A 404 is not retried, and -f makes it a failure.
get()  { say "fetching $1"; curl -fsSL --retry 3 -o "$2" "$1"; }
sha256() { { sha256sum "$1" 2>/dev/null || shasum -a 256 "$1"; } | cut -d' ' -f1; }
# /usr/bin/find + -print -quit: GNU find by absolute path (Git Bash can
# shadow bare `find` with the DOS one), and no `| head` for pipefail to
# turn into a silent death. Empty result is status 0 by design.
grab() { /usr/bin/find "$work" -type f -name "$1" -print -quit 2>/dev/null; }
place() {
  # A file the archive doesn't carry is skipped (each platform ships its
  # own subset); a failed install is a real error and propagates.
  local s; s=$(grab "$1")
  if [ -n "$s" ]; then
    install -m "$2" "$s" "$dest/$1"
    say "-> $dest/$1"
  fi
}

base="https://github.com/duckdb/duckdb/releases/download/$version"
for asset in "duckdb-shared-libs-$duck_plat.tar.gz" "duckdb-cli-$duck_plat.tar.gz"; do
  want=$(checksum "$asset")
  [ -n "$want" ] || fail "DuckDB $version has no $asset harbor knows the checksum of"
  get "$base/$asset" "$work/$asset" || fail "DuckDB $version has no $asset"
  [ "$(sha256 "$work/$asset")" = "$want" ] || fail "$asset does not match its recorded checksum"
  tar -xzf "$work/$asset" -C "$work"
done

# ---- is this the engine asked for, and can it serve harbor? ----------------
# Both questions are put to the binaries in the work tree, so one that fails
# either never lands in $dest. grep reads the names straight out of the
# binary — present on every platform, no nm/objdump dependency.
lib=
for name in libduckdb.dylib libduckdb.so duckdb.dll; do
  lib=$(grab "$name")
  [ -z "$lib" ] || break
done
# A fetch that carried no engine is a failure, not a quiet success — the
# same rule package-release.sh enforces.
[ -n "$lib" ] || fail "the archives contained no libduckdb"

# harbor binds this release's v2 C API and refuses a library without it at dlopen,
# later and less clearly than here. The name asked for is the one harbor's
# loader gates on (engine/mod.rs, `boot`), whole: it is no prefix of another
# symbol, so a library with a different v2 surface does not pass by accident.
grep -q duckdb_v2_table_function_set_stats_callback "$lib" 2>/dev/null \
  || fail "this libduckdb lacks the v2 C API harbor binds — harbor cannot serve with it."

# Each binary carries its version string.
cli=$(grab duckdb); [ -n "$cli" ] || cli=$(grab duckdb.exe)
[ -n "$cli" ] || fail "duckdb-cli-$duck_plat.tar.gz holds no duckdb CLI"
for bin in "$lib" "$cli"; do
  grep -q -- "$version" "$bin" 2>/dev/null || fail "$(basename "$bin") does not say it is DuckDB $version"
done

mkdir -p "$dest"
place libduckdb.dylib    0755
place libduckdb.so       0755
place duckdb.dll         0755
place duckdb.lib         0644
place duckdb             0755
place duckdb.exe         0755
place duckdb.h           0644
place duckdb_v2.h        0644
place duckdb_extension.h 0644
place duckdb_extension_v2.h 0644

echo "fetch-duckdb: DuckDB $version ready in $dest"
