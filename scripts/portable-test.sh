#!/usr/bin/env bash
# Runs setup.sh as a first-time user would, from a plain git clone, on this
# machine's own tools (GNU on Linux, BSD on macOS), up to the Docker build.
# A fake docker stands in for Docker, so this needs no Docker and starts
# nothing. Also checks the backup checksum helpers.
#
#   scripts/portable-test.sh
set -euo pipefail
src="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# A copy without .env, state or vendor/hive-api: a fresh clone.
git -C "$src" ls-files -z | (cd "$src" && xargs -0 tar -cf -) | tar -xf - -C "$work"
cd "$work"
[ ! -e .env ] && [ ! -e vendor/hive-api ] || fail "copy is not fresh"

# Sourcing the helpers must work before .env exists (setup does exactly that).
bash -c 'set -euo pipefail; . scripts/lib.sh; [ "$PROJECT" = hive ]' || fail "scripts/lib.sh fails without .env"

# An upgrade recreates Caddy only if its part of compose.yml changed.
grep -qx "      hive.caddyfile: \"$(cksum < Caddyfile | cut -d' ' -f1)\"" compose.yml ||
  fail "Caddyfile changed: set hive.caddyfile in compose.yml to $(cksum < Caddyfile | cut -d' ' -f1)"

mkdir fakebin
printf '#!/bin/sh\nexit 1\n' > fakebin/docker
printf '#!/bin/sh\necho "FAKE docker-compose $*"\nexit 42\n' > fakebin/docker-compose
chmod +x fakebin/*

run_setup() {
  local rc=0
  env -u COMPOSE_PROJECT_NAME PATH="$PWD/fakebin:$PATH" HIVE_PUBLIC_URL="$1" ${HIVE_API_REPO:+HIVE_API_REPO="$HIVE_API_REPO"} \
    bash ./setup.sh > out.log 2>&1 || rc=$?
  echo "$rc"
}

# 1. First run: no .env, no hive-api source.
rc="$(run_setup http://192.0.2.10)"
[ "$rc" = 42 ] || { cat out.log; fail "first setup stopped early (exit $rc), expected the fake Docker build"; }
grep -q "FAKE docker-compose build" out.log || { cat out.log; fail "setup did not reach the image build"; }
[ "$(cat vendor/hive-api/.vendored_commit)" = "$(tr -d ' \n' < HIVE_API_COMMIT)" ] || fail "hive-api not vendored at the pin"
[ -f vendor/hive-api/Cargo.toml ] || fail "vendored hive-api has no Cargo.toml"
grep -qx "HIVE_PUBLIC_URL=http://192.0.2.10" .env || fail ".env lacks HIVE_PUBLIC_URL"

# 2. Re-run after an upgrade: RELEASE changes, the release line is replaced.
echo release-one > RELEASE
run_setup http://192.0.2.10 >/dev/null
echo release-two > RELEASE
# A stale saved pin (setup re-run after git pull) is brought back to the bundle.
sed "s/^HIVE_API_COMMIT=.*/HIVE_API_COMMIT=stale/" .env > .env.t && mv .env.t .env && chmod 600 .env
rc="$(run_setup http://192.0.2.10)"
[ "$rc" = 42 ] || { cat out.log; fail "re-run exit $rc"; }
[ "$(grep -c '^HIVE_SERVER_RELEASE=' .env)" = 1 ] || fail "HIVE_SERVER_RELEASE not replaced exactly once"
grep -qx "HIVE_SERVER_RELEASE=release-two" .env || fail "HIVE_SERVER_RELEASE not updated"
grep -qx "HIVE_API_COMMIT=$(tr -d " \n" < HIVE_API_COMMIT)" .env || fail "HIVE_API_COMMIT not brought back to the pin"
grep -q "fetching hive-api" out.log && fail "re-run fetched hive-api again"
[ "$(stat -c %a .env 2>/dev/null || stat -f %Lp .env)" = 600 ] || fail ".env is not mode 600"

# 3. Backup checksums: made and checked with this machine's tool.
(
  . scripts/lib.sh
  b="$(mktemp -d)"
  echo a > "$b/x"; mkdir "$b/d"; echo b > "$b/d/y"
  (cd "$b" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 $SHA256 > SHA256SUMS)
  (cd "$b" && $SHA256 --quiet -c SHA256SUMS) || fail "checksums do not verify"
  echo changed > "$b/x"
  if (cd "$b" && $SHA256 --quiet -c SHA256SUMS) >/dev/null 2>&1; then fail "a changed file passed the checksum"; fi
  rm -rf "$b"
)

echo "portable setup test passed ($(uname -s))"
