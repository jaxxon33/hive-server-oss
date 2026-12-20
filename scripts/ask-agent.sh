#!/usr/bin/env bash
# Test helper: as the owner, ask an agent a question in a channel and wait for
# its reply. Prints "<request-id> <reply-id> <reply text>"; exits 1 on no reply.
#
#   scripts/ask-agent.sh <server-url> <owner-sk-file> <channel-name> <agent-pubkey> <question>
set -euo pipefail
SERVER="${1:?server}"; SKFILE="${2:?owner key file}"; CHANNEL="${3:?channel name}"; AGENT="${4:?agent pubkey}"; Q="${5:?question}"
SPRIG=ghcr.io/block/buzz-sprig@sha256:3a0e5878dd41cf3d175a343fb54be1a03540a1d5aedd408614d8e083f319256f
RELAY="${SERVER/#https:/wss:}"; RELAY="${RELAY/#http:/ws:}"
# The buzz CLI containers stand in for a phone. Map the server's name to this
# host for them, as agentd does for agents: containers often cannot resolve it
# (Tailscale names) and the host's own resolver can be stale.
SH="${SERVER#*://}"; SH="${SH%%/*}"; SH="${SH%:*}"
PHONE_NET=(); [[ "$SH" =~ ^[0-9.]+$ ]] || PHONE_NET=(--add-host "$SH:host-gateway")
SK="$(cat "$SKFILE")"
buzz() { docker run --rm -i ${PHONE_NET[@]+"${PHONE_NET[@]}"} --entrypoint buzz -e BUZZ_PRIVATE_KEY="$SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" "$@"; }
ch="$(buzz channels list | python3 -c 'import json,sys; print(next(c["channel_id"] for c in json.load(sys.stdin) if c["name"]==sys.argv[1]))' "$CHANNEL")"
req="$(printf '%s\n' "$Q" | buzz messages send --channel "$ch" --mention "$AGENT" --content - | python3 -c 'import json,sys; print(json.load(sys.stdin)["event_id"])')"
since="$(date +%s)"
for _ in $(seq 1 48); do
  reply="$(buzz messages get --channel "$ch" --limit 10 | python3 -c '
import json, sys
d = json.load(sys.stdin); d = d if isinstance(d, list) else d.get("messages", d)
r = [e for e in d if e["pubkey"] == sys.argv[1] and e["kind"] == 9 and e["created_at"] >= int(sys.argv[2]) - 5]
print(r[0]["id"] + " " + r[0]["content"].replace("\n", " ")[:200] if r else "")' "$AGENT" "$since")"
  [ -n "$reply" ] && { echo "$req $reply"; exit 0; }
  sleep 5
done
echo "$req NO-REPLY"; exit 1
