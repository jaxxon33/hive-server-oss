#!/usr/bin/env bash
# Copy hive-api's source at the pinned commit (HIVE_API_COMMIT) into
# vendor/hive-api, for release bundles. Needs a hive-api checkout: HIVE_API_REPO.
set -euo pipefail
cd "$(dirname "$0")/.."
commit="$(cat HIVE_API_COMMIT)"
repo="${HIVE_API_REPO:?set HIVE_API_REPO to a hive-api git checkout}"
rm -rf vendor/hive-api && mkdir -p vendor/hive-api
git -C "$repo" archive "$commit" | tar -x -C vendor/hive-api
echo "$commit" > vendor/hive-api/.vendored_commit
echo "vendored hive-api $commit"
