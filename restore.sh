#!/usr/bin/env bash
# Rebuild a Hive server from a backup.sh file, on this host:
#
#   HIVE_BACKUP_PASSPHRASE=... ./restore.sh <backup-file> [--force]
#
# Run it from an unpacked bundle of the SAME release as the backup (the
# relay and hive-api versions must match; upgrade afterwards). Point the
# server's name (HIVE_PUBLIC_URL in the backup) at this host.
#
# Refuses to touch a server that already has data unless --force, which
# replaces it.
set -euo pipefail
cd "$(dirname "$0")"
. scripts/lib.sh
umask 077

file="${1:?usage: restore.sh <backup-file> [--force]}"
force="${2:-}"
[ -f "$file" ] || die "no such file: $file"
pass="$(backup_passphrase)"

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
log "decrypting"
decrypt "$pass" < "$file" | tar -C "$work" -xf - 2>/dev/null || die "cannot decrypt: wrong passphrase or damaged file"
b="$work/b"
(cd "$b" && sha256sum --quiet -c SHA256SUMS) || die "backup contents fail their checksums"

m="$b/manifest.json"
[ "$(json_field "$m" relayImage)" = "$(relay_image)" ] ||
  die "backup is from relay $(json_field "$m" relayImage); this bundle has $(relay_image). Restore with the matching release, then upgrade."
[ "$(json_field "$m" hiveApiCommit)" = "$(hive_api_commit)" ] ||
  die "backup is from hive-api $(json_field "$m" hiveApiCommit); this bundle has $(hive_api_commit)."
log "backup from $(json_field "$m" created), release $(json_field "$m" serverRelease)"

# Tailscale mode: this machine must hold the same Tailscale name (the address
# is part of the data) and use its own socket path. Checked before anything
# is replaced.
ts_dir=""
if grep -q "^COMPOSE_FILE=.*compose.tailscale.yml" "$b/files/env"; then
  ts_name="$(grep "^HIVE_HOST=" "$b/files/env" | head -1 | cut -d= -f2-)"
  ts_name="${ts_name%:*}"
  log "Tailscale mode: checking this machine is $ts_name"
  ts_dir="$(tailscale_check "$ts_name")"
fi

existing=""
for v in postgres $BACKUP_VOLUMES; do
  docker volume inspect "$(volume_name "$v")" >/dev/null 2>&1 && existing="$existing $v"
done
if [ -n "$existing" ]; then
  [ "$force" = --force ] || die "this host already has Hive data (volumes:$existing). Use --force to replace it."
  log "--force: removing the existing server and its data"
  dc down -v --remove-orphans >/dev/null 2>&1 || true
  docker ps -aq --filter label=hive.agent | xargs -r docker rm -f >/dev/null
  for v in postgres valkey $BACKUP_VOLUMES; do docker volume rm -f "$(volume_name "$v")" >/dev/null 2>&1 || true; done
fi

log "settings and secrets"
rm -rf state
cp -p "$b/files/env" .env
[ -z "$ts_dir" ] || env_set TAILSCALE_SOCKET_DIR "$ts_dir" .env
cp -pR "$b/files/state" state
protect_state_files

for v in $BACKUP_VOLUMES; do
  [ -f "$b/volumes/$v.tgz" ] || continue
  log "volume $v"
  vol="$(volume_name "$v")"
  docker volume create --label "com.docker.compose.project=$PROJECT" --label "com.docker.compose.volume=$v" "$vol" >/dev/null
  docker run --rm -v "$vol:/v" -v "$b/volumes:/in:ro" --entrypoint tar "$HELPER_IMAGE" -C /v -xzpf "/in/$v.tgz"
done

log "database"
dc up -d postgres >/dev/null
# TCP, not the socket: on a new volume the image first runs a socket-only
# server for initdb, then restarts; the socket check can pass during that.
for _ in $(seq 1 60); do dc exec -T postgres pg_isready -h 127.0.0.1 -U buzz -d buzz >/dev/null 2>&1 && break; sleep 2; done
dc exec -T postgres pg_restore -U buzz -d buzz --clean --if-exists --no-owner --no-acl --exit-on-error < "$b/postgres.dump"

log "building and starting the server"
dc build --quiet hive-api agentd
dc up -d
set -a; . ./.env; set +a
for _ in $(seq 1 60); do local_curl "$HIVE_PUBLIC_URL/api/version" -fsS >/dev/null 2>&1 && break; sleep 5; done
local_curl "$HIVE_PUBLIC_URL/api/version" -fsS >/dev/null || die "hive-api did not come up; see: docker compose logs hive-api"
dc exec -T hive-api hive-api setup status | grep -q '"claimed":true' || die "restored server has no owner (unexpected)"
log "restored: $HIVE_PUBLIC_URL. Agents start within a minute."
