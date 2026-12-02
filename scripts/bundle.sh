#!/usr/bin/env bash
# Make a release bundle (what a server owner downloads): this repo at HEAD,
# hive-api source at the pinned commit, and a RELEASE stamp.
#
#   HIVE_API_REPO=<hive-api checkout> scripts/bundle.sh [out.tgz]
set -euo pipefail
cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "commit your changes first" >&2; exit 1; }
rel="$(git rev-parse HEAD)"
out="${1:-hive-server-${rel:0:12}.tgz}"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
git archive --prefix=hive-server/ HEAD | tar -x -C "$work"
echo "$rel" > "$work/hive-server/RELEASE"
(cd "$work/hive-server" && HIVE_API_REPO="${HIVE_API_REPO:?set HIVE_API_REPO}" scripts/vendor.sh >/dev/null)
tar -czf "$out" -C "$work" hive-server
echo "$out"
