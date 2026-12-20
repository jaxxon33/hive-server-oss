#!/usr/bin/env bash
# Gate 2 checks on a server that already has an owner and one agent (for
# example one made by gate1-e2e.sh). Run the phases in order around the
# operation being tested:
#
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> security
#       a non-owner key is refused on owner routes; a new claim code and a
#       second claim are refused once the server has an owner.
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> media-put
#       uploads a test image; prints its URL and sha256 (saved to ~/.hive-e2e-media).
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> media-check
#       downloads the saved image and compares its sha256.
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> stop
#       stops the first agent and restarts agentd; the agent must stay stopped.
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> stopped
#       (after a host reboot) the agent is still stopped.
#   scripts/gate2-e2e.sh <server-url> <owner-sk-file> start <question>
#       starts it again and asks it a question; prints request and reply ids.
#
# Run from the hive-server directory on the server. Needs hivectl on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
SERVER="${1:?server url}"; SKFILE="${2:?owner key file}"; PHASE="${3:?phase}"
SK="$(cat "$SKFILE")"
SPRIG=ghcr.io/block/buzz-sprig@sha256:3a0e5878dd41cf3d175a343fb54be1a03540a1d5aedd408614d8e083f319256f
RELAY="${SERVER/#https:/wss:}"; RELAY="${RELAY/#http:/ws:}"
# The buzz CLI containers stand in for a phone. Map the server's name to this
# host for them, as agentd does for agents: containers often cannot resolve it
# (Tailscale names) and the host's own resolver can be stale.
SH="${SERVER#*://}"; SH="${SH%%/*}"; SH="${SH%:*}"
PHONE_NET=(); [[ "$SH" =~ ^[0-9.]+$ ]] || PHONE_NET=(--add-host "$SH:host-gateway")
MEDIA_FILE="$HOME/.hive-e2e-media"
api() { hivectl api "$SERVER" "$SK" "$@"; }
jget() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
agent_id() { api GET /api/hosted/agents | jget "['agents'][0]['id']"; }
agent_state() { api GET "/api/hosted/agents/$1" | jget "['state']"; }
container_running() { docker ps -q --filter label=hive.agent --filter status=running | grep -q .; }
pass() { echo "PASS  $*"; }

case "$PHASE" in
security)
  read -r other_sk _ < <(hivectl keygen)
  for path in /api/hosted/agents /api/triage; do
    if out="$(hivectl api "$SERVER" "$other_sk" GET "$path" 2>&1)"; then die "non-owner key was allowed on $path: $out"; fi
    echo "non-owner GET $path -> $(echo "$out" | tail -1)"
  done
  if out="$(hivectl api "$SERVER" "$other_sk" POST "/api/hosted/agents/$(agent_id)/stop" '{}' 2>&1)"; then die "non-owner key stopped an agent"; fi
  echo "non-owner POST stop -> $(echo "$out" | tail -1)"
  if out="$(./claim-code.sh 2>&1)"; then die "a claim code was issued on a claimed server: $out"; fi
  echo "claim-code.sh -> $out"
  if out="$(hivectl api "$SERVER" "$other_sk" POST /api/setup/claim '{"code":"AAAA-BBBB-CCCC-DDDD"}' 2>&1)"; then die "second claim accepted: $out"; fi
  echo "second claim -> $(echo "$out" | tail -2 | tr '\n' ' ')"
  api GET /api/hosted/agents >/dev/null
  pass "security: owner still works; non-owner, new code and second claim refused"
  ;;
media-put)
  img="$(mktemp --suffix=.png)"
  python3 - "$img" <<'PY'
import os, struct, sys, zlib
w = h = 64
raw = b"".join(b"\0" + os.urandom(w * 3) for _ in range(h))
c = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
open(sys.argv[1], "wb").write(b"\x89PNG\r\n\x1a\n" + c(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + c(b"IDAT", zlib.compress(raw)) + c(b"IEND", b""))
PY
  url="$(docker run --rm ${PHONE_NET[@]+"${PHONE_NET[@]}"} -v "$img:/m.png:ro" --entrypoint buzz -e BUZZ_PRIVATE_KEY="$SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" upload file --file /m.png | jget "['url']")"
  sum="$(sha256sum "$img" | cut -d' ' -f1)"; rm -f "$img"
  echo "$url $sum" > "$MEDIA_FILE"
  pass "media uploaded: $url $sum"
  ;;
media-check)
  read -r url sum < "$MEDIA_FILE"
  # Media reads need the owner's Blossom get authorization.
  got="$(docker run --rm ${PHONE_NET[@]+"${PHONE_NET[@]}"} --entrypoint buzz -e BUZZ_PRIVATE_KEY="$SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" media get "$url" | sha256sum | cut -d' ' -f1)"
  [ "$got" = "$sum" ] || die "media $url: sha256 $got, expected $sum"
  pass "media intact: $url"
  ;;
stop)
  id="$(agent_id)"
  api POST "/api/hosted/agents/$id/stop" '{}' >/dev/null
  for _ in $(seq 1 30); do [ "$(agent_state "$id")" != running ] && break; sleep 2; done
  [ "$(agent_state "$id")" != running ] || die "agent did not stop"
  dc restart agentd >/dev/null 2>&1
  sleep 45
  st="$(agent_state "$id")"; echo "after agentd restart: $st"
  [ "$st" != running ] && ! container_running || die "agent came back after agentd restart"
  pass "stopped agent stays stopped across an agentd restart"
  ;;
stopped)
  id="$(agent_id)"
  for _ in $(seq 1 60); do curl -fsS "$SERVER/api/version" >/dev/null 2>&1 && break; sleep 5; done
  sleep 45
  st="$(agent_state "$id")"; echo "after reboot: $st"
  [ "$st" != running ] && ! container_running || die "agent came back after reboot"
  pass "stopped agent stays stopped across a host reboot"
  ;;
start)
  q="${4:?question}"; id="$(agent_id)"
  api POST "/api/hosted/agents/$id/start" '{}' >/dev/null
  for _ in $(seq 1 30); do [ "$(agent_state "$id")" = running ] && break; sleep 2; done
  [ "$(agent_state "$id")" = running ] || die "agent did not start"
  pk="$(api GET /api/hosted/agents | jget "['agents'][0]['pubkey']")"
  ch="$(docker run --rm ${PHONE_NET[@]+"${PHONE_NET[@]}"} --entrypoint buzz -e BUZZ_PRIVATE_KEY="$SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" channels list | jget "[0]['name']")"
  sleep 20
  scripts/ask-agent.sh "$SERVER" "$SKFILE" "$ch" "$pk" "$q"
  pass "agent started again and replied"
  ;;
*) die "unknown phase: $PHASE" ;;
esac
