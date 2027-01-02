#!/bin/sh
# Verify the daemon reached through the actual mount before loading agent data.
set -eu
fail() { echo "agentd: $*" >&2; exit 1; }
[ "$(id -u)" = 10001 ] || fail 'unexpected service UID'
[ "${DOCKER_HOST:-}" = unix:///var/run/docker.sock ] && [ -z "${DOCKER_CONTEXT:-}" ] ||
    fail 'expected the local socket and no Docker context'
options=$(timeout 10 docker info --format '{{range .SecurityOptions}}{{println .}}{{end}}') ||
    fail 'cannot check the daemon'
printf '%s\n' "$options" | grep -Fxq 'name=rootless' || fail 'a rootless Docker daemon is required'
[ -w "$AGENTD_DATA_DIR" ] || fail 'agent data directory is not writable'
[ -r "$AGENTD_TOKEN_FILE" ] || fail 'agent token is not readable'
[ -x "$(dirname "$AGENTD_OWNER_FILE")" ] || fail 'owner directory is inaccessible'
if [ -e "$AGENTD_OWNER_FILE" ]; then
    [ -r "$AGENTD_OWNER_FILE" ] || fail 'owner file is not readable'
fi
exec hive-agentd
