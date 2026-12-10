#!/bin/sh
# Build (if needed) and run the Rust cortex-owner-tools tool: ACP smoke, paid probes, client recipes, owner setup commands, settings API and maintenance.
# Usage: scripts/cortex-owner-tools.sh <command> [args...]
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
command -v cargo >/dev/null 2>&1 || PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
cargo build --locked --offline --quiet --manifest-path "$root/Cargo.toml" -p cortex-owner-tools
exec "${CARGO_TARGET_DIR:-$root/target}/debug/cortex-owner-tools" "$@"
