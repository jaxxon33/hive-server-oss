#!/usr/bin/env bash
# Subscription agents end to end, on a claimed server (for example one made by
# gate1-e2e.sh). Run the phases in order:
#
#   scripts/subscription-e2e.sh <server-url> <owner-sk-file> setup <cli> <model>
#       adds the <cli> subscription connection, creates and authorizes an
#       agent on it, puts it in a new channel, and checks that it waits for
#       the sign-in instead of starting.
#   (the owner runs: sudo ./hive login <cli>)
#   scripts/subscription-e2e.sh <server-url> <owner-sk-file> check <cli>
#       the server's sign-in check passes and lists the plan's models.
#   scripts/subscription-e2e.sh <server-url> <owner-sk-file> ask <cli> <question>
#       the agent starts, answers only its owner, and replies in its channel.
#
# <cli> is claude, chatgpt, antigravity or grok. Run from the hive-server
# directory on the server. Needs hivectl on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
SERVER="${1:?server url}"; SKFILE="${2:?owner key file}"; PHASE="${3:?phase}"; CLI="${4:?cli}"
case "$CLI" in claude|chatgpt|antigravity|grok) ;; *) die "unknown cli $CLI";; esac
SK="$(cat "$SKFILE")"
SPRIG="$(agent_image)"
RELAY="${SERVER/#https:/wss:}"; RELAY="${RELAY/#http:/ws:}"
SH="${SERVER#*://}"; SH="${SH%%/*}"; SH="${SH%:*}"
PHONE_NET=(); [[ "$SH" =~ ^[0-9.]+$ ]] || PHONE_NET=(--add-host "$SH:host-gateway")
buzz() { docker run --rm -i ${PHONE_NET[@]+"${PHONE_NET[@]}"} --entrypoint buzz -e BUZZ_PRIVATE_KEY="$SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" "$@"; }
api() { hivectl api "$SERVER" "$SK" "$@"; }
jget() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
pass() { echo "PASS  $*"; }
STATE="$HOME/.hive-e2e-sub-$CLI"   # agent id, pubkey and channel name from setup
agent_json() { api GET "/api/hosted/agents/$(cut -d' ' -f1 "$STATE")"; }

case "$PHASE" in
setup)
  MODEL="${5:?model}"
  caps="$(curl -fsS "$SERVER/api/setup/status")"
  echo "$caps" | python3 -c '
import json,sys
h = json.load(sys.stdin)["capabilities"]["hosted"]
assert "subscription-providers-v1" in h["capabilities"] and "provider-check-v1" in h["capabilities"], h
assert sys.argv[1] + "-subscription" in h["providerKinds"], h' "$CLI"
  if out="$(api PUT "/api/hosted/providers/$CLI-keytest" "{\"kind\":\"$CLI-subscription\",\"apiKey\":\"sk-test\",\"createOnly\":true}" 2>&1)"; then
    die "a subscription connection took an API key: $out"
  fi
  if ! api GET /api/hosted/providers | grep -q "\"id\":\"$CLI\""; then
    api PUT "/api/hosted/providers/$CLI" "{\"kind\":\"$CLI-subscription\",\"createOnly\":true}"
  fi
  req="$(python3 -c 'import uuid; print(uuid.uuid4())')"
  created="$(api POST /api/hosted/agents "{\"name\":\"$CLI plan agent\",\"instructions\":\"You are a test agent on the owner's own plan. Reply briefly.\",\"providerId\":\"$CLI\",\"model\":\"$MODEL\",\"requestId\":\"$req\"}")"
  id="$(echo "$created" | jget "['id']")"; pk="$(echo "$created" | jget "['pubkey']")"
  tag="$(hivectl auth-tag "$SK" "$pk")"
  api POST "/api/hosted/agents/$id/authorize" "$(python3 -c 'import json,sys; print(json.dumps({"authTag": sys.argv[1]}))' "$tag")" >/dev/null
  echo "$id $pk e2e-$CLI" > "$STATE"
  if docker volume inspect "$(volume_name "login-$CLI")-ready" >/dev/null 2>&1; then
    echo "(already signed in to $CLI: skipping the not-signed-in checks)"
  else
    for _ in $(seq 1 20); do
      err="$(agent_json | jget "['lastError']")"; [[ "$err" == *"hive login $CLI"* ]] && break; sleep 3
    done
    echo "lastError: $err"; [[ "$err" == *"sudo ./hive login $CLI"* ]] || die "the agent does not say how to sign in"
    [ "$(agent_json | jget "['state']")" != running ] || die "it runs without a sign-in"
    signed="$(api POST "/api/hosted/providers/$CLI/check" '{}' | jget "['signedIn']")"
    [ "$signed" = False ] || die "the check passed without a sign-in"
    pass "setup: connection takes no key; agent $id waits for the $CLI sign-in; check says not signed in"
  fi
  ch="$(buzz channels create --name "e2e-$CLI" --type stream --visibility private | jget "['channel_id']")"
  buzz channels add-member --channel "$ch" --pubkey "$pk" --role bot >/dev/null
  echo "next: sudo ./hive login $CLI"
  ;;
check)
  result="$(api POST "/api/hosted/providers/$CLI/check" '{}')"; echo "$result"
  [ "$(echo "$result" | jget "['signedIn']")" = True ] || die "not signed in"
  [ "$(api GET /api/hosted/providers | python3 -c 'import json,sys; print([p for p in json.load(sys.stdin)["providers"] if p["id"]==sys.argv[1]][0]["signIn"]["signedIn"])' "$CLI")" = True ]
  pass "check: $CLI signed in; models: $(echo "$result" | jget "['models']")"
  ;;
ask)
  Q="${5:?question}"
  read -r id pk channel < "$STATE"
  for _ in $(seq 1 40); do [ "$(agent_json | jget "['state']")" = running ] && break; sleep 3; done
  [ "$(agent_json | jget "['state']")" = running ] || die "the agent did not start: $(agent_json | jget "['lastError']")"
  # Owner-only, enforced by the harness (the env, never its secrets).
  docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "hive-agent-$id" \
    | grep -E '^BUZZ_ACP_(RESPOND_TO|ALLOWED_RESPOND_TO|AGENT_COMMAND)=' | sort
  [ "$(docker inspect --format '{{range .Mounts}}{{.Name}}:{{.Destination}} {{end}}' "hive-agent-$id")" = "$(volume_name "login-$CLI"):/login " ] \
    || die "the agent's mounts are not just its sign-in"
  out="$(scripts/ask-agent.sh "$SERVER" "$SKFILE" "$channel" "$pk" "$Q")" || die "no reply: $out"
  echo "$out"
  pass "ask: $CLI agent $id answered its owner"
  ;;
*) die "unknown phase $PHASE";;
esac
