#!/usr/bin/env bash
# Back up this Hive server into one encrypted file:
#
#   HIVE_BACKUP_PASSPHRASE=... ./backup.sh [output-file]
#
# Contains everything needed to rebuild the server on a new host: the relay
# database, media, agent keys, provider keys, the installation key, settings
# and secrets. Keep the passphrase somewhere other than this server.
#
# The relay, hive-api, agentd and storage pause for the copy (usually under a
# minute). Agents keep running and reconnect. Not included: agents' own
# scratch files inside their containers (rebuilt from scratch on restore) and
# the cache (valkey).
set -euo pipefail
cd "$(dirname "$0")"
. scripts/lib.sh
umask 077
gpg --dump-options | grep -Fx -- --force-aead >/dev/null || die "GnuPG with AEAD support required"

out="${1:-backups/hive-$(date -u +%Y%m%dT%H%M%SZ).hbk}"
pass="$(backup_passphrase new)"
[[ ${#pass} -ge 12 && "$pass" != *$'\n'* ]] || die "use at least 12 characters on one line"
[ -f .env ] || die "no .env here: run setup.sh first"
mkdir -p "$(dirname "$out")"

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir -p "$work/b/volumes" "$work/b/files"
b="$work/b"

paused=()
resume() { [ ${#paused[@]} -eq 0 ] || dc start "${paused[@]}" >/dev/null 2>&1; paused=(); }
trap 'resume; rm -rf "$work"' EXIT

log "pausing relay, hive-api, agentd and storage for a consistent copy"
for s in relay hive-api agentd seaweed; do
  if dc ps --services --filter status=running 2>/dev/null | grep -qx "$s"; then paused+=("$s"); fi
done
[ ${#paused[@]} -eq 0 ] || dc stop "${paused[@]}" >/dev/null 2>&1

log "database"
dc exec -T postgres pg_dump -U buzz -d buzz -Fc > "$b/postgres.dump"
[ -s "$b/postgres.dump" ] || die "database dump is empty"

for v in $BACKUP_VOLUMES; do
  vol="$(volume_name "$v")"
  if docker volume inspect "$vol" >/dev/null 2>&1; then
    log "volume $v"
    docker run --rm -v "$vol:/v:ro" -v "$b/volumes:/out" --entrypoint tar "$HELPER_IMAGE" \
      -C /v -czf "/out/$v.tgz" .
  fi
done

resume
log "server resumed"

cp -p .env "$b/files/env"
cp -pR state "$b/files/state"
release_manifest > "$b/manifest.json"
(cd "$b" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 $SHA256 > SHA256SUMS)

python3 scripts/check-backup.py --validate "$b"
log "encrypting"
tar -C "$work" -cf - b | encrypt "$pass" > "$out.partial"
mv "$out.partial" "$out"
chmod 600 "$out"
log "backup written: $out ($(du -h "$out" | cut -f1))"

if [ -n "${HIVE_BACKUP_RCLONE_DEST:-}" ]; then
  dest="${HIVE_BACKUP_RCLONE_DEST%/}/$(basename "$out")"
  rclone copyto --immutable "$out" "$dest"
  rclone cat "$dest" | cmp - "$out" || die "remote verification failed"
fi
if [ -n "${HIVE_BACKUP_HEARTBEAT_URL:-}" ]; then
  curl -fsS --proto '=https' --max-time 15 "$HIVE_BACKUP_HEARTBEAT_URL" >/dev/null
fi
