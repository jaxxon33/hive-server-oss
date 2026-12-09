# Subscription agent image

Agents on a **subscription** connection (`claude-subscription`,
`chatgpt-subscription`, `antigravity-subscription`, `grok-subscription`) run
this image instead of `buzz-sprig`. It is the same harness (buzz-acp, copied
from the pinned `buzz-sprig` image) driving the vendor's own coding app over
ACP:

| Connection | App | Adapter | Sign-in (`sudo ./hive login …`) |
|---|---|---|---|
| Claude | Claude Code | claude-agent-acp | `claude auth login --claudeai` |
| ChatGPT | Codex | codex-acp | `codex login --device-auth` |
| Google | Antigravity CLI | built in (`agy acp`) | `agy acp --login` |
| Grok | Grok Build CLI | built in (`grok agent stdio`) | `grok login --device-auth` |

- Every app is the vendor's published build, unmodified: npm packages from
  `package-lock.json`, the other two as checksum-pinned downloads (see the
  Dockerfile). Auto-update is off; upgrade by changing the pins.
- No credentials are in the image. Each sign-in lives in the Docker volume
  `<project>_login-<cli>`, mounted at `/login` only into that kind of agent
  and the check container. `bin/<cli>-acp` points each app at `/login`.
- `bin/hive-check <cli>` opens one session the way the agent will and prints
  `{"signedIn":…,"models":[…]}` (agentd's `POST /providers/{id}/check`).

## Why these adapter versions

The pinned buzz-acp opens with `initialize {protocolVersion: 2, clientInfo}`,
an early form of ACP v2. Adapters built on `@agentclientprotocol/sdk` that
implement the final v2 reject it (`invalid initialize params: info`):
claude-agent-acp from 0.95.0 and codex-acp from 2.3.0. So this image pins
claude-agent-acp 0.87.0 with Claude Code 2.1.318 (the pair Hive's own
maintainers run) and codex-acp 2.2.2 with its Codex 0.160.1. Move them forward
together with a buzz-acp that speaks final v2.

Grok wants an `authenticate` call with its cached sign-in before the first
session, which buzz-acp does not send. `lib/grok-auth.js` sends that one call,
as Grok's docs show, and otherwise relays messages unchanged.
