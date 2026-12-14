#!/usr/bin/env bash
# Gate 1 end-to-end test, standing in for the Hive app:
# claim a fresh server → add a provider connection → create an agent →
# sign its authorization → wait for it to run → message it → get a reply.
#
#   scripts/gate1-e2e.sh <server-url> <claim-code> <provider-base-url> <model> [provider-api-key]
#
# With E2E_EXPECT_REPLY set, every message the agent posts must be exactly
# that text, or the test fails. Use it with the mock model, whose answer is
# fixed (tools/mock-provider.py):
#   E2E_EXPECT_REPLY="$(tools/mock-provider.py --answer)" scripts/gate1-e2e.sh ...
# Unset, any message from the agent passes (a real model's words vary),
# except with the mock's model name "mock-model", which always checks.
#
# Needs: hivectl (tools/hivectl) on PATH, docker (for the buzz CLI in the
# agent image), python3. Prints the request and reply event ids.
set -euo pipefail
SERVER="${1:?server url}"; CODE="${2:?claim code}"; PROVIDER_URL="${3:?provider base url}"; MODEL="${4:?model}"; KEY="${5:-}"
if [ "$MODEL" = mock-model ] && [ -z "${E2E_EXPECT_REPLY+set}" ]; then
  E2E_EXPECT_REPLY="$(python3 "$(dirname "$0")/../tools/mock-provider.py" --answer)"; export E2E_EXPECT_REPLY
fi
SPRIG=ghcr.io/block/buzz-sprig@sha256:3a0e5878dd41cf3d175a343fb54be1a03540a1d5aedd408614d8e083f319256f
RELAY="${SERVER/#https:/wss:}"; RELAY="${RELAY/#http:/ws:}"
# The buzz CLI containers stand in for a phone. Map the server's name to this
# host for them, as agentd does for agents: containers often cannot resolve it
# (Tailscale names) and the host's own resolver can be stale.
SH="${SERVER#*://}"; SH="${SH%%/*}"; SH="${SH%:*}"
PHONE_NET=(); [[ "$SH" =~ ^[0-9.]+$ ]] || PHONE_NET=(--add-host "$SH:host-gateway")
jget() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
step() { echo; echo "== $*"; }

read -r OWNER_SK OWNER_PK < <(hivectl keygen)
echo "owner (fresh key on this 'phone'): $OWNER_PK"
# Test only: keep the owner key so the run can be inspected or continued.
OWNER_FILE="${E2E_OWNER_FILE:-$HOME/.hive-e2e-owner.key}"
(umask 077; echo "$OWNER_SK" > "$OWNER_FILE")
echo "owner key saved to $OWNER_FILE"
api() { hivectl api "$SERVER" "$OWNER_SK" "$@"; }
buzz() { docker run --rm -i "${PHONE_NET[@]}" --entrypoint buzz -e BUZZ_PRIVATE_KEY="$OWNER_SK" -e BUZZ_RELAY_URL="$RELAY" "$SPRIG" "$@"; }

step "server status (handshake before the claim)"
status="$(curl -fsS "$SERVER/api/setup/status")"; echo "$status"
INSTALL_PK="$(echo "$status" | jget "['installPubkey']")"
[ "$(echo "$status" | jget "['claimed']")" = False ]

step "claim"
api POST /api/setup/claim "{\"code\":\"$CODE\"}"

step "wait for normal mode"
for i in $(seq 1 60); do api GET /api/hosted/agents >/dev/null 2>&1 && break; sleep 2; done
api GET /api/hosted/agents

step "server status after the claim: same identity, our owner, hosted capabilities"
status="$(curl -fsS "$SERVER/api/setup/status")"; echo "$status"
python3 - "$status" "$INSTALL_PK" "$OWNER_PK" <<'PY'
import json, sys
s, install, owner = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3]
assert s["claimed"] is True and s["owner"] == owner and s["ownerSource"] == "claim", s
assert s["installPubkey"] == install, "install identity changed across the claim"
assert s["authRequired"] is True
assert s["mode"] == "normal" and "device-pairing-v1" in s["capabilities"]["bootstrap"], s
assert "owner-nip98-v1" in s["capabilities"]["bootstrap"]
hosted = s["capabilities"]["hosted"]
assert hosted["available"] is True and "agent-create-request-id-v1" in hosted["capabilities"], hosted
assert "provider-create-only-v1" in hosted["capabilities"], hosted
PY

step "provider connection (key masked in output)"
body="{\"kind\":\"openai-compatible\",\"baseUrl\":\"$PROVIDER_URL\"${KEY:+,\"apiKey\":\"$KEY\"}}"
api PUT /api/hosted/providers/test "${body%\}},\"createOnly\":true}"

step "create-only refuses an existing id (no key reuse at a new endpoint)"
if api PUT /api/hosted/providers/test '{"kind":"openai-compatible","baseUrl":"https://wrong.example/v1","createOnly":true}' >/dev/null 2>&1; then
  echo "create-only replaced an existing connection" >&2; exit 1
fi
[ "$(api GET /api/hosted/providers | jget "['providers'][0]['baseUrl']")" = "$PROVIDER_URL" ]
echo "refused"

step "create agent (with a client requestId)"
REQ_ID="$(python3 -c 'import uuid; print(uuid.uuid4())')"
create_body() { echo "{\"name\":\"$1\",\"instructions\":\"You are a helpful test agent. Reply briefly.\",\"providerId\":\"test\",\"model\":\"$MODEL\",\"requestId\":\"$REQ_ID\"}"; }
created="$(api POST /api/hosted/agents "$(create_body "Test Agent")")"
echo "$created"
ID="$(echo "$created" | jget "['id']")"; AGENT_PK="$(echo "$created" | jget "['pubkey']")"
[ "$(echo "$created" | jget "['replayed']")" = False ]

step "retry the same create (lost reply): same agent, no duplicate"
again="$(api POST /api/hosted/agents "$(create_body "Test Agent")")"
[ "$(echo "$again" | jget "['id']")" = "$ID" ] && [ "$(echo "$again" | jget "['replayed']")" = True ]
[ "$(echo "$again" | jget "['authPreimage']")" = "nostr:agent-auth:$AGENT_PK:" ]
[ "$(api GET /api/hosted/agents | jget "['agents'].__len__()")" = 1 ]
echo "replayed $ID"

step "same requestId, different intent: refused"
if api POST /api/hosted/agents "$(create_body "Another Name")" >/dev/null 2>&1; then echo "conflicting create was accepted" >&2; exit 1; fi
[ "$(api GET /api/hosted/agents | jget "['agents'].__len__()")" = 1 ]
echo "refused"

step "owner signs the agent's authorization"
TAG="$(hivectl auth-tag "$OWNER_SK" "$AGENT_PK")"
api POST "/api/hosted/agents/$ID/authorize" "$(python3 -c 'import json,sys; print(json.dumps({"authTag": sys.argv[1]}))' "$TAG")"

step "wait for the agent to run"
for i in $(seq 1 60); do
  state="$(api GET "/api/hosted/agents/$ID" | jget "['state']")"
  [ "$state" = running ] && break; sleep 3
done
echo "state: $state"; [ "$state" = running ]

step "channel, membership, message"
CH="$(buzz channels create --name e2e-test --type stream --visibility private | jget "['channel_id']")"
buzz channels add-member --channel "$CH" --pubkey "$AGENT_PK" --role bot >/dev/null
sleep 5
REQ="$(echo "What is 2 plus 3? Answer in one short sentence." | buzz messages send --channel "$CH" --mention "$AGENT_PK" --content - | jget "['event_id']")"
echo "request event: $REQ"

step "wait for the reply"
for i in $(seq 1 40); do
  reply="$(buzz messages get --channel "$CH" --limit 10 | python3 -c "
import json,sys
d=json.load(sys.stdin); d=d if isinstance(d,list) else d.get('messages',d)
r=[e for e in d if e['pubkey']=='$AGENT_PK' and e['kind']==9]
print(r[0]['id']+' '+r[0]['content'].replace(chr(10),' ') if r else '')")"
  [ -n "$reply" ] && break; sleep 5
done
[ -n "$reply" ] || { echo "no reply"; exit 1; }
echo "reply event: $reply"

if [ -n "${E2E_EXPECT_REPLY+set}" ]; then
  step "every agent message is exactly E2E_EXPECT_REPLY"
  buzz messages get --channel "$CH" --limit 10 | python3 -c "
import json,os,sys
d=json.load(sys.stdin); d=d if isinstance(d,list) else d.get('messages',d)
want=os.environ['E2E_EXPECT_REPLY']
r=[e for e in d if e['pubkey']=='$AGENT_PK' and e['kind']==9]
if not r: sys.exit('no agent message')
for e in r:
    eid, got = e['id'], e['content']
    if got!=want: sys.exit(f'reply {eid} is not the expected text\n  want: {want!r}\n  got:  {got!r}')
print(f'{len(r)} agent message(s), all exactly {want!r}')"
fi

step "the reply as hive-api shows it (triage)"
api GET /api/triage | python3 -c "
import json,sys
for t in json.load(sys.stdin)['threads']:
    if t['rootId']=='$REQ': print(t['channelName'], t['rootSnippet'], '→ last', t['lastId'], t['lastPubkey'][:8])"

step "anonymous requests are refused (review #1: private reads and writes)"
anon() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
for path in /api/triage "/api/triage/thread?root=$REQ" "/api/hosted/agents"; do
  code="$(anon "$SERVER$path")"; echo "GET $path -> $code"; [ "$code" = 401 ]
done
code="$(anon -X POST -H 'content-type: application/json' -H 'x-buzz-triage: 1' \
  -d "{\"action\":\"snooze\",\"rootIds\":[\"$REQ\"]}" "$SERVER/api/triage")"
echo "POST /api/triage snooze -> $code"; [ "$code" = 401 ]

step "stop, then start again (review #1: Start after a clean exit)"
api POST "/api/hosted/agents/$ID/stop" '{}' >/dev/null
for i in $(seq 1 30); do
  state="$(api GET "/api/hosted/agents/$ID" | jget "['state']")"
  [ "$state" != running ] && break; sleep 2
done
echo "after stop: $state"; [ "$state" != running ]
api POST "/api/hosted/agents/$ID/start" '{}' >/dev/null
for i in $(seq 1 30); do
  state="$(api GET "/api/hosted/agents/$ID" | jget "['state']")"
  [ "$state" = running ] && break; sleep 2
done
echo "after start: $state"; [ "$state" = running ]

echo; echo "PASS  owner=$OWNER_PK agent=$AGENT_PK channel=$CH request=$REQ reply=${reply%% *}"
