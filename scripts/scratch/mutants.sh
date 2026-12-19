#!/usr/bin/env bash
# One mutation sitting: `scripts/check.sh mutants` with cargo-mutants'
# arguments given as this script's own, so every sitting starts with the same
# words and one allow rule (and one sandbox exclusion) in
# .claude/settings.json matches it, where a leading `MUTANTS_ARGS=...`
# matches none. The exclusion is needed: check.sh runs the sitting in a bwrap
# sandbox of its own under a systemd user scope, and neither starts inside
# an agent's sandbox.
#
#   bash scripts/scratch/mutants.sh -p sharerr --file crates/sharerr/src/web/peers.rs -j 2
#   bash scripts/scratch/mutants.sh --shard 0/2 --file crates/sharerr/src/gossip.rs
#   bash scripts/scratch/mutants.sh --iterate --file crates/sharerr/src/gossip.rs
#
# The arguments reach cargo-mutants word-split, as MUTANTS_ARGS does, so none
# may hold whitespace. With none the run covers the whole workspace.
set -euo pipefail

for arg in "$@"; do
  case "$arg" in
  *[[:space:]]*)
    echo "mutants.sh: '$arg' holds whitespace, which MUTANTS_ARGS cannot carry" >&2
    exit 2
    ;;
  esac
done

export MUTANTS_ARGS="$*"
exec "$(dirname "${BASH_SOURCE[0]}")/../check.sh" mutants
