#!/usr/bin/env bash
#
# Install the CodeQL bundle scripts/run_codeql.sh looks for, at the version the
# pinned github/codeql-action uses (its src/defaults.json `bundleVersion`), so
# a local scan matches CI's. Downloads the full Linux bundle (about 580 MB)
# with `gh`, checks it against the release's own SHA-256 file, and extracts it
# so `~/.codeql/codeql/codeql` exists. `CODEQL_HOME` overrides the location,
# the same variable run_codeql.sh reads.
#
#   bash scripts/scratch/install_codeql.sh [BUNDLE_TAG]
#
# BUNDLE_TAG defaults to the one below; bump it with the action's pin.

set -euo pipefail

tag="${1:-codeql-bundle-v2.27.6}"
home="${CODEQL_HOME:-$HOME/.codeql}"
asset="codeql-bundle-linux64.tar.zst"

if [ -x "$home/codeql/codeql" ]; then
  echo "already installed: $("$home/codeql/codeql" version --format=terse) at $home"
  exit 0
fi

download="$(mktemp -d "${TMPDIR:-/tmp}/codeql-bundle.XXXXXX")"
cleanup() {
  # Only ever the directory mktemp just made, never a path from elsewhere.
  case "$download" in
  */codeql-bundle.??????) rm -f "$download"/codeql-bundle-* && rmdir "$download" ;;
  esac
}
trap cleanup EXIT

echo "downloading $tag/$asset"
gh release download "$tag" --repo github/codeql-action \
  --pattern "$asset" --pattern "$asset.checksum.txt" --dir "$download"

echo "checking its SHA-256"
(cd "$download" && sha256sum -c "$asset.checksum.txt")

mkdir -p "$home"
echo "extracting to $home"
tar --zstd -xf "$download/$asset" -C "$home"

echo "installed: $("$home/codeql/codeql" version --format=terse) at $home"
