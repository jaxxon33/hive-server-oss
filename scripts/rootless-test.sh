#!/usr/bin/env bash
# Test the image gate with no Docker access and no real credentials.
set -euo pipefail
cd "$(dirname "$0")/.."
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd_root=$PWD
cd "$work"
export PATH="$work:$PATH" DOCKER_HOST=unix:///var/run/docker.sock DOCKER_CONTEXT=
export AGENTD_DATA_DIR="$work" AGENTD_OWNER_FILE="$work/owner" AGENTD_TOKEN_FILE="$work/token"
touch token
cat >id <<'STUB'
#!/bin/sh
echo "${TEST_UID:-10001}"
STUB
cat >docker <<'STUB'
#!/bin/sh
[ "$1" = info ] && [ "$2" = --format ] || exit 2
echo "${TEST_MODE:-name=rootless}"
exit "${TEST_EXIT:-0}"
STUB
printf '#!/bin/sh\necho started\n' >hive-agentd
chmod +x docker id hive-agentd
run_gate() { sh "$cd_root/agentd/rootless-entrypoint.sh"; }
deny() {
    local status=0
    run_gate >out 2>err || status=$?
    [ "$status" = 1 ] && [ ! -s out ] && grep -Fq "$1" err || { echo "expected refusal: $1"; exit 1; }
}
[ "$(run_gate)" = started ]
touch owner
[ "$(TEST_MODE=$'name=seccomp\nname=rootless\nname=cgroupns' run_gate)" = started ]
TEST_UID=0 deny 'service UID'
TEST_EXIT=1 deny 'cannot check'
TEST_MODE=name=seccomp deny 'rootless Docker'
TEST_MODE=name=rootless-other deny 'rootless Docker'
DOCKER_CONTEXT=other deny 'local socket'
DOCKER_HOST=tcp://example.invalid deny 'local socket'
AGENTD_DATA_DIR="$work/missing" deny 'data directory'
AGENTD_TOKEN_FILE="$work/missing" deny 'agent token'
AGENTD_OWNER_FILE="$work/missing/owner" deny 'owner directory'
echo 'rootless startup checks passed (2 allowed, 9 refused)'
