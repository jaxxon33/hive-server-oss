#!/usr/bin/env bash
# hive-server setup: generate this installation's secrets, start the stack and
# print a one-use claim code. Safe to re-run: existing secrets are kept.
#
#   HIVE_PUBLIC_URL=https://hive.example.com ./setup.sh
#
# HIVE_PUBLIC_URL must be how phones reach this server. With https:// Caddy
# gets a certificate automatically (ports 80 and 443 must be reachable).
# A Tailscale name (https://<machine>.<tailnet>.ts.net) gets its certificate
# from this machine's Tailscale instead; nothing has to be open to the internet.
set -euo pipefail
cd "$(dirname "$0")"
umask 077
mkdir -p state
chmod 700 state

. scripts/lib.sh
hex() { head -c "$1" /dev/urandom | od -An -tx1 | tr -d ' \n'; }
put() { grep -q "^$1=" "$3" 2>/dev/null || echo "$1=$2" >> "$3"; }
val() { grep "^$1=" "$2" | head -1 | cut -d= -f2-; }

: "${HIVE_PUBLIC_URL:=$(val HIVE_PUBLIC_URL .env 2>/dev/null || true)}"
: "${HIVE_PUBLIC_URL:?set HIVE_PUBLIC_URL, e.g. https://hive.example.com}"
HIVE_PUBLIC_URL="${HIVE_PUBLIC_URL%/}"
case "$HIVE_PUBLIC_URL" in https://*|http://*) ;; *) echo "HIVE_PUBLIC_URL must start with https:// or http://" >&2; exit 1;; esac
host="${HIVE_PUBLIC_URL#*://}"
ws="${HIVE_PUBLIC_URL/#https:/wss:}"; ws="${ws/#http:/ws:}"
site="$HIVE_PUBLIC_URL"; [[ "$HIVE_PUBLIC_URL" == https://* ]] && site="$host"
name="${host%:*}"   # without a port

# Agents run in containers, which often cannot resolve this name (Tailscale)
# or reach it through the router (a home server's public address). Point the
# name at this host for them; Caddy still checks it is the right site.
if [[ ! "$name" =~ ^[0-9.]+$ && "$name" != \[* ]]; then
  agent_add_host="$name:host-gateway"
fi

if [[ "$name" == *.ts.net ]]; then
  [ "$(uname -s)" = Linux ] || { echo "Tailscale mode needs a Linux host (Caddy reads tailscaled's socket). On this machine use a domain name or http://<lan-ip>." >&2; exit 1; }
  [[ "$HIVE_PUBLIC_URL" == https://* ]] || { echo "A Tailscale name needs https:// (the certificate comes from Tailscale)" >&2; exit 1; }
  ts_dir="$(tailscale_check "$name")"
fi

# Compose variables (.env): service passwords and public addresses.
touch .env state/relay.env
put HIVE_PUBLIC_URL "$HIVE_PUBLIC_URL" .env
put HIVE_HOST "$host" .env
put HIVE_SITE "$site" .env
put RELAY_URL "$ws" .env
env_set HIVE_API_COMMIT "$(hive_api_commit)" .env  # follows the bundle when setup is run again
# The release follows the bundle, also when setup is run again after an upgrade.
[ ! -f RELEASE ] || env_set HIVE_SERVER_RELEASE "$(tr -d ' \n' < RELEASE)" .env
put POSTGRES_PASSWORD "$(hex 24)" .env
put REDIS_PASSWORD "$(hex 24)" .env
put S3_ACCESS_KEY "hive$(hex 8)" .env
put S3_SECRET_KEY "$(hex 24)" .env
[ -z "${agent_add_host:-}" ] || put AGENT_ADD_HOST "$agent_add_host" .env
if [ -n "${ts_dir:-}" ]; then
  put COMPOSE_FILE compose.yml:compose.tailscale.yml .env
  env_set TAILSCALE_SOCKET_DIR "$ts_dir" .env  # this machine's path: re-running setup repairs it
fi

# Storage credentials file for SeaweedFS.
set -a; . ./.env; set +a
cat > state/s3.json <<JSON
{"identities":[{"name":"relay","credentials":[{"accessKey":"$S3_ACCESS_KEY","secretKey":"$S3_SECRET_KEY"}],"actions":["Admin","Read","Write","List","Tagging"]}]}
JSON

# hive-api <-> agentd shared token.
[ -s state/agentd-token ] || hex 32 > state/agentd-token
protect_state_files

# A release bundle carries hive-api's source. A plain git clone of this repo
# does not: fetch it at the pinned commit (HIVE_API_COMMIT).
vendor_hive_api

echo "Building images (first run takes a while)..."
dc build --quiet hive-api agentd

# The installation key lives in hive-api's state; the relay only gets its pubkey.
install_pub="$(dc run --rm --no-deps -T hive-api setup init)"
touch state/relay.env
# Always rewrite: the key comes from hive-api state, which can be newer than
# this file (a reset volume). A stale owner key makes the claim fail with 403.
env_set RELAY_OWNER_PUBKEY "$install_pub" state/relay.env
put BUZZ_RELAY_PRIVATE_KEY "$(hex 32)" state/relay.env
put BUZZ_GIT_HOOK_HMAC_SECRET "$(hex 32)" state/relay.env
put RELAY_URL "$ws" state/relay.env
put BUZZ_MEDIA_BASE_URL "$HIVE_PUBLIC_URL/media" state/relay.env
put BUZZ_CORS_ORIGINS "$HIVE_PUBLIC_URL" state/relay.env

dc up -d
echo "Waiting for the server..."
for _ in $(seq 1 60); do
  local_curl "$HIVE_PUBLIC_URL/api/version" -fsS >/dev/null 2>&1 && break
  sleep 5
done
local_curl "$HIVE_PUBLIC_URL/api/setup/status" -fsS || { echo "hive-api did not come up; see: docker compose logs hive-api" >&2; exit 1; }
echo
if dc exec -T hive-api hive-api setup status | grep -q '"claimed":true'; then
  echo "This server already has an owner."
else
  code="$(dc exec -T hive-api hive-api setup claim-code)"
  echo
  echo "Server:      $HIVE_PUBLIC_URL"
  echo "Server key:  $install_pub"
  echo "Claim code:  $code   (one use, expires in 60 minutes)"
  echo
  echo "Open Hive, choose Set up my server, and enter these. A new code: ./claim-code.sh"
fi
