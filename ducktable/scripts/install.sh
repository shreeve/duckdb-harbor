#!/usr/bin/env bash
# The installer is ducktable/install.sh. This runs it for links that name this path.
set -euo pipefail
[ -z "${DUCKTABLE_DEST:-}" ] || export DEST="$DUCKTABLE_DEST"
curl -fsSL https://raw.githubusercontent.com/shreeve/duckdb-harbor/main/ducktable/install.sh | bash -s -- "$@"
