#!/usr/bin/env bash
# Build and test the dependency-free kernel without network access.
#
# Why: the analytical stack (Arrow/DataFusion/Parquet) needs a crate registry,
# but geon-core must always be verifiable offline (ADR-0009). This script
# temporarily narrows the workspace to geon-core, runs the tests, and restores
# the manifest even on failure.
set -euo pipefail
cd "$(dirname "$0")/.."

BACKUP="$(mktemp)"
cp Cargo.toml "$BACKUP"
restore() { cp "$BACKUP" Cargo.toml; rm -f "$BACKUP"; }
trap restore EXIT

python3 - <<'PY'
import re
p = "Cargo.toml"
s = open(p).read()
s = re.sub(r"members = \[[^\]]*\]", 'members = ["crates/geon-core"]', s, count=1, flags=re.S)
open(p, "w").write(s)
PY

cargo test -p geon-core --lib --offline "$@"
