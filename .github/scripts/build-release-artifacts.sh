#!/usr/bin/env bash
# Build native dist artifacts with locked dependencies and check that exact build.
set -euo pipefail

tools="$(mktemp -d)"
trap 'rm -rf "$tools"' EXIT
export KKT_RELEASE_CARGO="$(command -v cargo)"
export KKT_RELEASE_CARGO_MESSAGES="${KKT_RELEASE_CARGO_MESSAGES:-$tools/cargo.jsonl}"
: > "$KKT_RELEASE_CARGO_MESSAGES"
cp .github/scripts/cargo-locked.sh "$tools/cargo"
chmod +x "$tools/cargo"
export PATH="$tools:$PATH"

dist build "$@"
python3 .github/scripts/check-release-features.py "$KKT_RELEASE_CARGO_MESSAGES" >&2
