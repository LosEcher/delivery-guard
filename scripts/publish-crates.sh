#!/usr/bin/env bash
# Publish the workspace crates to crates.io.
#
# Default is a dry run: `cargo publish --dry-run` for each crate in dependency
# order. `--publish` performs the real upload and REQUIRES CARGO_REGISTRY_TOKEN
# in the environment (never store the token in the repository).
#
#   scripts/publish-crates.sh            # verify only (no network write)
#   scripts/publish-crates.sh --publish  # irreversible upload
#
# Notes
#  - crates.io versions are immutable; bump the crate version first.
#  - sandbox-run's package name is `sandbox-run-cli` (binary: sandbox-run);
#    the bare name `sandbox-run` on crates.io is an unrelated crate.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

publish=0
for arg in "$@"; do
    case "$arg" in
        --publish) publish=1 ;;
        -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

CRATES=(fmtguard verify-gate unirun sandbox-run-cli)
MANIFESTS=(
    crates/fmtguard/Cargo.toml
    crates/verify-gate/Cargo.toml
    crates/unirun/Cargo.toml
    crates/sandbox-run/Cargo.toml
)

if [ "$publish" = 1 ] && [ -z "${CARGO_REGISTRY_TOKEN:-}" ]; then
    echo "publish-crates: CARGO_REGISTRY_TOKEN is not set; refusing to publish" >&2
    exit 2
fi

for i in "${!CRATES[@]}"; do
    crate="${CRATES[$i]}"
    manifest="${MANIFESTS[$i]}"
    version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$manifest" | head -1)"
    echo "=== $crate $version"
    if [ "$publish" = 1 ]; then
        cargo publish --manifest-path "$manifest" --locked
    else
        cargo publish --manifest-path "$manifest" --locked --dry-run
    fi
done

echo "publish-crates: done (mode=$([ "$publish" = 1 ] && echo publish || echo dry-run))"
