# shellcheck shell=bash
# Shared helpers for setup/backup/restore/upgrade. Sourced from the bundle root.

dc() { if docker compose version >/dev/null 2>&1; then docker compose "$@"; else docker-compose "$@"; fi; }
log() { echo "[$(date -u +%H:%M:%S)] $*" >&2; }
die() { echo "error: $*" >&2; exit 1; }

# The compose project, as Compose itself picks it: the environment, then .env.
# No .env yet (a first setup) is fine: "|| true" keeps set -e from exiting.
PROJECT="${COMPOSE_PROJECT_NAME:-$(sed -n 's/^COMPOSE_PROJECT_NAME=//p' .env 2>/dev/null | tail -1 || true)}"
PROJECT="${PROJECT:-hive}"
volume_name() { echo "${PROJECT}_$1"; }

protect_state_files() {
  chmod 700 state
  chmod 600 .env state/relay.env
  # Each file is bind-mounted read-only to its non-root service. The private
  # state directory keeps the files accessible only to its owner on the host.
  chmod 644 state/s3.json state/agentd-token
}

# Volumes copied by backup.sh. postgres is dumped instead; valkey is a cache.
# Subscription sign-ins (login-<cli>, made by ./hive login) are left out on
# purpose: a backup file should not carry live account tokens. Sign in again
# after a restore.
BACKUP_VOLUMES="hive-state agentd seaweed git caddy-data"

# Rebuild the subscription agent image, only on servers that use it (one has
# signed in with ./hive login). Agents already created keep the image they
# were started with until they are recreated.
build_cli_if_used() {
  local vol
  vol="$(docker volume ls -q --filter label=hive=login --filter "name=^$(volume_name login-)" | head -1)"
  [ -z "$vol" ] || dc --profile subscriptions build --quiet agent-cli
}

# Any image already pinned in compose.yml with tar and sh in it.
HELPER_IMAGE="$(grep -o 'postgres:17-alpine@sha256:[0-9a-f]*' compose.yml | head -1)"

# curl this server through its own Caddy (127.0.0.1), whatever DNS says. The
# host's resolver can be wrong about its own name: a new Tailscale name can be
# cached as "no address" (seen on systemd-resolved), and a moved server's name
# may still point at the old machine. TLS still checks the real name.
#   local_curl <url> [curl options]
local_curl() {
  local url="$1"; shift
  local rest="${url#*://}"; local hostport="${rest%%/*}" host port
  host="${hostport%:*}"; port="${hostport##*:}"
  if [ "$host" = "$hostport" ]; then case "$url" in https://*) port=443;; *) port=80;; esac; fi
  # --noproxy: a proxy in the environment must not answer for this server.
  if [[ "$host" =~ ^[0-9.]+$ || "$host" == \[* ]]; then curl --noproxy '*' "$@" "$url"
  else curl --noproxy '*' --resolve "$host:$port:127.0.0.1" "$@" "$url"; fi
}

# sha256sum (Linux) or shasum (macOS); same output and check format.
if command -v sha256sum >/dev/null 2>&1; then SHA256=sha256sum; else SHA256="shasum -a 256"; fi

# hive-api's source, for building its image. Release bundles carry it in
# vendor/hive-api; a git clone gets it here from the public repo, at the
# pinned commit only (HIVE_API_REPO: use a local checkout instead).
HIVE_API_GIT="${HIVE_API_GIT:-https://github.com/jaxxon33/hive-api-oss.git}"
vendor_hive_api() {
  local want tmp
  want="$(hive_api_commit)"
  [ "$(cat vendor/hive-api/.vendored_commit 2>/dev/null)" = "$want" ] && return 0
  if [ -n "${HIVE_API_REPO:-}" ]; then scripts/vendor.sh >/dev/null; return; fi
  command -v git >/dev/null 2>&1 ||
    die "vendor/hive-api is missing. Use a release bundle (https://github.com/jaxxon33/hive-server-oss/releases) or install git"
  log "fetching hive-api $want (not in a release bundle, so this is a git clone)"
  tmp="$(mktemp -d)"
  git clone -q "$HIVE_API_GIT" "$tmp/hive-api" ||
    { rm -rf "$tmp"; die "could not clone $HIVE_API_GIT"; }
  HIVE_API_REPO="$tmp/hive-api" scripts/vendor.sh >/dev/null ||
    { rm -rf "$tmp"; die "hive-api commit $want not found in $HIVE_API_GIT"; }
  rm -rf "$tmp"
}

relay_image() { grep -o 'ghcr.io/block/buzz@sha256:[0-9a-f]*' compose.yml | head -1; }
agent_image() { grep -o 'ghcr.io/block/buzz-sprig@sha256:[0-9a-f]*' compose.yml | head -1; }
hive_api_commit() { tr -d ' \n' < HIVE_API_COMMIT; }
server_release() {
  if [ -f RELEASE ]; then tr -d ' \n' < RELEASE
  elif git rev-parse HEAD >/dev/null 2>&1; then git rev-parse HEAD
  else echo unknown; fi
}

release_manifest() {
  cat <<JSON
{"format":1,"created":"$(date -u +%Y-%m-%dT%H:%M:%SZ)","serverRelease":"$(server_release)","relayImage":"$(relay_image)","hiveApiCommit":"$(hive_api_commit)","agentImage":"$(agent_image)"}
JSON
}

# Passphrase from HIVE_BACKUP_PASSPHRASE, or asked for (twice when $1 = new).
backup_passphrase() {
  if [ -n "${HIVE_BACKUP_PASSPHRASE:-}" ]; then printf '%s' "$HIVE_BACKUP_PASSPHRASE"; return; fi
  [ -t 0 ] || die "set HIVE_BACKUP_PASSPHRASE (no terminal to ask on)"
  local a b
  read -rsp "Backup passphrase: " a; echo >&2
  if [ "${1:-}" = new ]; then read -rsp "Again: " b; echo >&2; [ "$a" = "$b" ] || die "passphrases differ"; fi
  [ ${#a} -ge 12 ] || die "use a passphrase of at least 12 characters"
  printf '%s' "$a"
}

encrypt() {
  gpg --no-options --batch --no-symkey-cache --pinentry-mode loopback --passphrase-fd 3 \
    --symmetric --force-aead --cipher-algo AES256 --compress-algo none --s2k-count 65011712 \
    --output - 3< <(printf '%s' "$1")
}

decrypt_file() {
  if head -c 8 "$2" | LC_ALL=C grep -aqx Salted__; then
    log "legacy backup: verify the source independently before restoring"
    openssl enc -d -aes-256-cbc -pbkdf2 -iter 600000 -pass fd:3 -in "$2" -out "$3" 3< <(printf '%s' "$1")
  else
    gpg --no-options --batch --no-symkey-cache --pinentry-mode loopback --passphrase-fd 3 \
      --status-fd 1 --output "$3" --decrypt -- "$2" 3< <(printf '%s' "$1") | grep -Fx '[GNUPG:] DECRYPTION_OKAY' >/dev/null
  fi
}

# Read one string field from a one-line JSON manifest (no python on the server).
json_field() { sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p" "$1"; }

# Replace or add KEY=VALUE in an env file (setup's put() never replaces).
env_set() {
  local tmp; tmp="$(mktemp "$3.XXXX")"
  { grep -v "^$1=" "$3" 2>/dev/null || true; echo "$1=$2"; } > "$tmp" && chmod 600 "$tmp" && mv "$tmp" "$3"
}

# Tailscale mode (an address ending .ts.net). Caddy gets the directory that
# holds tailscaled.sock, not the socket itself: tailscaled recreates the socket
# when it restarts, and a bind of the old file would go dead.
tailscale_socket_dir() {
  local s
  if [ -n "${TAILSCALE_SOCKET:-}" ]; then  # chosen by hand: that one or nothing
    [ -S "$TAILSCALE_SOCKET" ] && [ "$(basename "$TAILSCALE_SOCKET")" = tailscaled.sock ] || return 1
    dirname "$TAILSCALE_SOCKET"; return
  fi
  for s in /var/run/tailscale/tailscaled.sock /run/tailscale/tailscaled.sock \
           /var/snap/tailscale/common/socket/tailscaled.sock; do
    [ -n "$s" ] && [ -S "$s" ] && [ "$(basename "$s")" = tailscaled.sock ] && { dirname "$s"; return; }
  done
  return 1
}

# Check this machine can serve <name> over Tailscale HTTPS; print the socket
# directory. Asks the same tailscaled that Caddy will use (through its socket,
# so no tailscale command is needed) and refuses unless it answers.
tailscale_check() {
  local name="$1" dir status self certs
  dir="$(tailscale_socket_dir)" || die "Tailscale is not running here (no tailscaled.sock). Install it and run: sudo tailscale up"
  status="$(curl -fsS -m 10 --unix-socket "$dir/tailscaled.sock" -H "Sec-Tailscale: localapi" \
    "http://local-tailscaled.sock/localapi/v0/status?peers=false" 2>/dev/null | tr -d ' \n\t')" ||
    die "could not ask Tailscale (at $dir/tailscaled.sock) for this machine's name"
  self="$(grep -o '"Self":{[^}]*"DNSName":"[^"]*"' <<<"$status" | sed 's/.*"DNSName":"\([^"]*\)"/\1/' || true)"
  [ "$self" = "$name." ] ||
    die "this machine's Tailscale name is ${self:-unknown}, not $name (see: tailscale status)"
  certs="$(grep -o '"CertDomains":\[[^]]*\]' <<<"$status" || true)"
  grep -qF "\"$name\"" <<<"$certs" ||
    die "turn on HTTPS certificates for your tailnet: Tailscale admin console > DNS > HTTPS Certificates"
  tailscale_cert "$dir" "$name"
  echo "$dir"
}

# Get the certificate once, now, so a failure is reported here and nothing
# keeps retrying. Otherwise Caddy asks again on every connection and Tailscale
# soon blocks the whole tailnet for a while ("too many requests"). tailscaled
# keeps the certificate and Caddy then gets it from there.
# Asking for a certificate needs root on the socket, so this runs in the
# (pinned, already needed) relay image as root. The reply holds the private
# key: it stays inside that throwaway container.
tailscale_cert() {
  local dir="$1" name="$2" result
  log "getting the Tailscale certificate for $name (the first time can take a minute)"
  # Success needs curl to finish (exit 0), HTTP 200 and a whole certificate.
  # The reply body is printed only for an HTTP error, and never if it looks
  # like key or certificate material.
  result="$(docker run --rm --user 0 --network none -v "$dir:/ts" --entrypoint sh "$(relay_image)" -c '
    code=$(curl -sS -m 180 -o /tmp/r -w "%{http_code}" --unix-socket /ts/tailscaled.sock \
      -H "Sec-Tailscale: localapi" "http://local-tailscaled.sock/localapi/v0/cert/$1?type=pair" 2>/tmp/e); rc=$?
    if [ "$rc" = 0 ] && [ "$code" = 200 ] && grep -q "BEGIN CERTIFICATE" /tmp/r && grep -q "END CERTIFICATE" /tmp/r; then
      echo OK
    else
      body=""
      case "$code" in [45]??) grep -q -e "-----" /tmp/r || body=": $(head -c 300 /tmp/r | tr "\n" " ")";; esac
      echo "HTTP $code, curl exit $rc$body $(head -c 200 /tmp/e | tr "\n" " ")"
    fi
    rm -f /tmp/r' sh "$name" 2>&1 | tail -1)"
  [ "$result" = OK ] && return 0
  die "Tailscale could not issue a certificate for $name yet ($result).
Wait 15 minutes, then run this again. Repeated tries make Tailscale wait longer."
}
