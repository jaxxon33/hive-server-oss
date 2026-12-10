#!/usr/bin/env bash
# Upgrade this Hive server to a new release bundle, with automatic rollback:
#
#   HIVE_BACKUP_PASSPHRASE=... ./upgrade.sh <new-hive-server-bundle.tgz>
#
# 1. Checks the new release lists its relay + hive-api pair as tested (COMPAT).
# 2. Takes a full backup (backups/pre-upgrade-*.hbk).
# 3. Keeps the current release's files in releases/<release>/.
# 4. Installs the new files, rebuilds, restarts and health-checks.
# 5. If the check fails, puts the old files back and restores the backup.
#    The relay migrates its database on start, so the old release cannot just
#    restart on the upgraded database: the backup is what makes rollback safe.
#
# Settings and secrets (.env, state/) are kept as they are.
set -euo pipefail
cd "$(dirname "$0")"
. scripts/lib.sh

bundle="${1:?usage: upgrade.sh <new-bundle.tgz>}"
[ -f "$bundle" ] || die "no such file: $bundle"
[ -f .env ] || die "no .env here: run setup.sh first"
export HIVE_BACKUP_PASSPHRASE="$(backup_passphrase new)"

new="$(mktemp -d)"; trap 'rm -rf "$new"' EXIT
tar -xzf "$bundle" -C "$new"
# Bundles may have one top-level directory.
[ -f "$new/compose.yml" ] || { inner="$(find "$new" -mindepth 1 -maxdepth 1 -type d | head -1)"; new="${inner:?bundle has no compose.yml}"; }
[ -f "$new/compose.yml" ] && [ -f "$new/HIVE_API_COMMIT" ] && [ -f "$new/COMPAT" ] || die "not a hive-server bundle (needs compose.yml, HIVE_API_COMMIT, COMPAT)"

old_release="$(server_release)"
new_relay="$(cd "$new" && relay_image)"; new_api="$(cd "$new" && hive_api_commit)"
grep -qE "^${new_relay}[[:space:]]+${new_api}([[:space:]]|$)" "$new/COMPAT" ||
  die "the new release does not list relay $new_relay with hive-api $new_api as tested (COMPAT)"
log "upgrading $old_release (relay $(relay_image | cut -c1-40)…, hive-api $(hive_api_commit | cut -c1-12))"
log "      to $(cd "$new" && server_release) (relay ${new_relay:0:40}…, hive-api ${new_api:0:12})"

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
backup="backups/pre-upgrade-$stamp.hbk"
./backup.sh "$backup"

# Release files = everything except this installation's own data.
keep() { case "$1" in .env|state|backups|releases) return 1;; esac; }
saved="releases/${old_release:0:12}-$stamp"
mkdir -p "$saved"
for f in * .[!.]*; do [ -e "$f" ] && keep "$f" && cp -pR "$f" "$saved/"; done
log "previous release kept in $saved"

# Returns non-zero on any failure (a full disk, a permission error). It runs
# inside `if`, where set -e is off, so every step is checked explicitly.
install_from() {
  local src="$1" f
  for f in *; do
    if keep "$f"; then rm -rf "$f" || return 1; fi
  done
  if [ "${HIVE_UPGRADE_FAIL_TEST:-}" = install ]; then
    HIVE_UPGRADE_FAIL_TEST=""  # fail the upgrade's copy only, not the rollback's
    log "HIVE_UPGRADE_FAIL_TEST=install: failing after the old files were removed"; return 1
  fi
  for f in "$src"/* "$src"/.[!.]*; do
    [ -e "$f" ] || continue
    if keep "$(basename "$f")"; then cp -pR "$f" . || return 1; fi
  done
  [ -f compose.yml ] && [ -f HIVE_API_COMMIT ] && [ -f restore.sh ] || return 1
  sed -i "s/^HIVE_API_COMMIT=.*/HIVE_API_COMMIT=$(hive_api_commit)/" .env || return 1
  if [ -f RELEASE ]; then
    sed -i '/^HIVE_SERVER_RELEASE=/d' .env && echo "HIVE_SERVER_RELEASE=$(tr -d ' \n' < RELEASE)" >> .env || return 1
  fi
}

healthy() {
  set -a; . ./.env; set +a
  for _ in $(seq 1 60); do
    if local_curl "$HIVE_PUBLIC_URL/api/version" -fsS >/dev/null 2>&1 &&
       dc exec -T hive-api hive-api setup status 2>/dev/null | grep -q '"claimed":true' &&
       [ -z "$(dc ps --services --filter status=exited 2>/dev/null | grep -vx seaweed-init || true)" ]; then
      [ -z "${HIVE_UPGRADE_FAIL_TEST:-}" ] || { log "HIVE_UPGRADE_FAIL_TEST=$HIVE_UPGRADE_FAIL_TEST: treating the upgrade as failed"; return 1; }
      return 0
    fi
    sleep 5
  done
  return 1
}

log "installing the new release"
if install_from "$new" && dc build --quiet hive-api agentd && build_cli_if_used && dc up -d --remove-orphans && healthy; then
  echo "$stamp $old_release -> $(server_release)" >> state/releases.log
  log "upgrade done: $(server_release). Backup kept: $backup"
  exit 0
fi

log "UPGRADE FAILED: rolling back to $old_release from $backup"
install_from "$saved" ||
  die "could not put the old release back. Its files are in $saved: copy them here by hand, then run ./restore.sh $backup --force"
./restore.sh "$backup" --force
echo "$stamp $old_release -> $(cd "$new" && server_release) FAILED, rolled back" >> state/releases.log
die "upgrade failed and was rolled back to $old_release; nothing was lost before the backup at $stamp"
