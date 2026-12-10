# Pinned components

Every image is pinned by digest. Change a pin only together with a full
`scripts/gate1-e2e.sh` run on a fresh server, and record it here.

| Component | Image / source | Pin | Licence |
|---|---|---|---|
| Relay | ghcr.io/block/buzz | sha256:895be537eba197617995a1872de6dc40be9ce235587166dd70369eebfc04a437 (rev 12f3d510011b, 2026-11-07; migrations 0084–0086) | Apache-2.0 |
| Agent runtime (buzz-acp + buzz-agent + buzz-dev-mcp) | ghcr.io/block/buzz-sprig | sha256:3a0e5878dd41cf3d175a343fb54be1a03540a1d5aedd408614d8e083f319256f (rev 66c3d6917ddd, 2026-11-05) | Apache-2.0 |
| Database | postgres:17-alpine | sha256:3540c0362c809df084ffac0ae69fe794515f9de92692f02178bcdce0ef0302ac | PostgreSQL |
| Cache (Redis protocol) | valkey/valkey:8-alpine | sha256:2602ace2be6569bc2bbb06f873776516ab9089821525be34f4305c67eb9db02a | BSD-3-Clause |
| Object storage (S3) | chrislusf/seaweedfs 4.50 | sha256:c2658820e763294a9e9de7b36c81e59b879e3459148351aee4e31a126ca64860 | Apache-2.0 |
| HTTPS proxy | caddy:2-alpine | sha256:ae5e525ca6773b0a4ce579c774cb39b3147e1576084139229517bdbcfe3ed812 | Apache-2.0 |
| hive-api | jaxxon33/hive-api-oss (built from source) | commit in `HIVE_API_COMMIT` | Apache-2.0 |
| hive-agentd | this repo, `agentd/` (built from source) | this repo's commit | Apache-2.0 |
| Build base | rust:1.98-slim-trixie | sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 | MIT/Apache-2.0 |
| Runtime base | debian:trixie-slim | sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2 | DFSG |
| Subscription agent image (agent-cli/, built by `./hive login`) | Debian base node:24-trixie-slim + buzz-sprig's binary (above) + the CLIs below | node@sha256:83079001d4ca6bf276035aa1c7b819b9542fc87a858a4fdc52ccc014bbf92143 | MIT (Node) |
| Claude Code + claude-agent-acp | npm @anthropic-ai/claude-code, @agentclientprotocol/claude-agent-acp | 2.1.318, 0.87.0 (agent-cli/package-lock.json; why: agent-cli/README.md) | Anthropic terms (Claude Code); Apache-2.0 (adapter) |
| Codex + codex-acp | npm @openai/codex, @agentclientprotocol/codex-acp | 0.160.1, 2.2.2 (agent-cli/package-lock.json) | Apache-2.0 |
| Antigravity CLI | Google release linux-x64 tarball | 1.5.27-6126849739325440, sha512 in agent-cli/Dockerfile | Google Antigravity terms |
| Grok Build CLI | xAI release agent-host linux-x86_64 | 2.0.15, sha256 in agent-cli/Dockerfile | xAI terms |
| Docker CLI (agentd only) | docker:27-cli | sha256:851f91d241214e7c6db86513b270d58776379aacc5eb9c4a87e5b47115e3065c | Apache-2.0 |

Upstream Buzz's own compose bundle still uses MinIO (`minio/minio:RELEASE.2025-09-07…`), but
those images can no longer be pulled (checked 2026-11-06), and Redis 7.4 is RSALv2/SSPL.
SeaweedFS and Valkey replace them; the relay works with both (Gate 1 run).

The relay runs its own SQL migrations on start (`BUZZ_AUTO_MIGRATE=true`). hive-api
reads relay tables directly, so the relay and hive-api pins move together.

The subscription CLIs are the vendors' unmodified builds. Their terms (checked
2026-12-09) allow each person to sign in with their own plan on a server they
control; Hive never handles the sign-in. Bump them together with an end-to-end
sign-in check per CLI.
