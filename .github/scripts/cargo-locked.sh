#!/usr/bin/env bash
# dist 0.33.1 does not pass --locked itself. Put this script on PATH as cargo,
# with KKT_RELEASE_CARGO pointing to the real Cargo executable.
set -euo pipefail
case "${1:-}" in
    build)
        echo "release cargo $* --locked" >&2
        if [[ -n "${KKT_RELEASE_CARGO_MESSAGES:-}" ]]; then
            "$KKT_RELEASE_CARGO" "$@" --locked | tee -a "$KKT_RELEASE_CARGO_MESSAGES"
        else
            exec "$KKT_RELEASE_CARGO" "$@" --locked
        fi
        ;;
    metadata|fetch)
        echo "release cargo $1 --locked" >&2
        exec "$KKT_RELEASE_CARGO" "$@" --locked
        ;;
    *) exec "$KKT_RELEASE_CARGO" "$@" ;;
esac
