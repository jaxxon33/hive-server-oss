# hive-server

One self-hosted Hive installation: the Buzz relay, its database and storage,
hive-api (what the Hive apps talk to), and hive-agentd (runs the owner's agents,
one container each). The stack uses Block's stock
[Buzz relay and agent runtime](https://github.com/block/buzz). See
[VERSIONS.md](VERSIONS.md) for image digests and [GUIDE.md](GUIDE.md) for
installation and the first message with the
[Linux client](https://github.com/jaxxon33/hive-linux-oss) or the Hive app for
[iPhone, iPad and Mac](https://github.com/jaxxon33/hive-apple-source).

## Install

Download the latest bundle (`hive-server-<release>.tgz` and `SHA256SUMS`) from
[Releases](https://github.com/jaxxon33/hive-server-oss/releases) and unpack it
on a Linux host with Docker and Compose v2. A `git clone` of this repo works
too: setup then fetches hive-api's source at the pinned commit (needs `git`).
Then run setup with your HTTPS address:

```bash
HIVE_PUBLIC_URL=https://hive.example.com ./setup.sh
```

`setup.sh` generates every secret, builds hive-api and hive-agentd from pinned
source, starts the stack behind Caddy (automatic HTTPS for an `https://` URL)
and prints a one-use claim code (60 minutes). `./claim-code.sh` makes a new one.
In Hive Settings, save the address and use **Check server setup** to
verify the installation key and enter the claim code.
Step-by-step for server owners, including Tailscale: [GUIDE.md](GUIDE.md).

### macOS (Docker Desktop or OrbStack)

For trying Hive out. Production is a Linux host ([GUIDE.md](GUIDE.md)). Tested
end to end on an Apple silicon Mac with OrbStack and an `http://<lan-ip>`
address: setup, an agent's reply, backup, restore, upgrade and rollback.
Docker Desktop and an `https://` domain on a Mac have not been tested.

- Run the commands **without `sudo`**: Docker Desktop and OrbStack run as you.
- Use a domain name with ports 80 and 443 forwarded to this Mac, or
  `http://<lan-ip>` for testing on your own network. Tailscale mode
  (`.ts.net`) needs a Linux host.
- Apple silicon: the server and API-key agents run natively. Subscription
  sign-ins (`./hive login`, every provider) are x86-64 only for now.
- Keep the Mac awake while it serves: System Settings → Energy → prevent
  automatic sleeping.
- Check the bundle with `shasum -a 256 -c SHA256SUMS`.

## How it fits together

| Service | Reachable from | Holds |
|---|---|---|
| caddy | the internet (80/443) | TLS certificates |
| relay | caddy | relay key (`state/relay.env`) |
| hive-api | caddy (`/api/*`, `/tv`) | installation key, owner, triage state |
| agentd | hive-api only (private network, bearer token) | agent keys, provider API keys, Docker socket |
| agent containers | the internet only (separate `hive_agents` network) | their own key (env) |
| postgres, valkey, seaweed | relay / hive-api only | data |

- **First owner.** The relay's configured owner is a server-held *installation
  key*. A claim (NIP-98-signed, bound to the one-use code) makes the claimer a
  relay admin and the Hive owner. Recovery: whoever holds the server's disk
  holds the installation key.
- **Agents.** `POST /api/hosted/agents` reserves an agent and its key on the
  server; the phone signs the NIP-OA authorization; agentd checks it against
  the owner and starts a `buzz-sprig` container (`--cap-drop ALL`,
  `no-new-privileges`, memory/CPU/pids limits, no host mounts, no Docker socket).
  Stop survives restarts; crashes retry 5 times.
- **Provider keys** go to `PUT /api/hosted/providers/{id}` and stay in agentd.
  Responses never include them.

## Backup, restore, upgrade

```bash
./backup.sh                          # backups/hive-<time>.hbk, asks for a passphrase
./restore.sh <file.hbk>              # on a new host, from the same release's bundle
./upgrade.sh <new-bundle.tgz>        # backs up, upgrades, rolls back on failure
```

- **Backup** is one encrypted file: database, media, agent and provider keys,
  the installation key, settings and secrets. Keep it, and the passphrase, off
  this server. The server pauses for about a minute; agents keep running.
- **Restore** needs the bundle of the same release as the backup (it checks)
  and the same address (`HIVE_PUBLIC_URL`): point the name at the new host.
  It refuses to overwrite a server that has data unless `--force`.
- **Upgrade** only accepts a release whose relay + hive-api pair is listed in
  its `COMPAT` file. If the new release fails its health check, it puts the
  old files back and restores the pre-upgrade backup.
- Set `HIVE_BACKUP_PASSPHRASE` to run these without a terminal.

## Database access

hive-api logs in as `hive_reader`, which can only read the relay tables
it uses (`scripts/db-reader.sh`, run by the `db-reader` service on every
start). It never sees the database owner's password.

## Test

`scripts/portable-test.sh` runs setup as a first-time user would, from a clean
copy, up to the image build (a fake Docker; nothing starts). CI runs it on
Linux and macOS.

The other checks that need no server are below. They need Node, Python 3 and
Rust (CI uses 1.98.0):

```bash
node --test agent-cli/lib/acp-guard.test.js agent-cli/lib/grok-status.test.js
python3 scripts/gate1_reply_test.py
cargo test --locked --manifest-path agentd/Cargo.toml
```

The end-to-end test needs a freshly installed, unclaimed server:

```bash
cargo install --path tools/hivectl
scripts/gate1-e2e.sh http://<server> <claim-code> <provider-base-url> <model> [api-key]
```

It needs `hivectl` (installed by the first line), Docker and Python 3. It claims the
server with a fresh key, creates an agent, messages it and waits for a reply.

To test without a real model, run the mock provider (`tools/mock-provider.py
<port>`) and give the test `http://<this-host>:<port>/v1` and the model
`mock-model`. The mock's answer is fixed, so the test then fails unless every
message from the agent is exactly that answer (set `E2E_EXPECT_REPLY` to check
another exact text).

After that run, on the same server and with the mock model still running:

```bash
scripts/critical-e2e.py http://<server> ~/.hive-e2e-owner.key
```

It checks sign-in, pairing, messages, threads and mentions, then that
everything carries on after the agent loses its network and after the relay,
hive-api and the database restart. Use a throwaway server only. CI runs both
tests on a new server for every pull request (`.github/workflows/e2e.yml`).

## Known gaps (Gate 2+)

Instructions are flattened to one line (env file); no presence check yet;
images are built on the server rather than published; restore cannot move to a
new address (the relay keys data by host name); hive-api source is vendored by
`scripts/vendor.sh` (bundles) or fetched by `setup.sh` (git clones).

### Scheduled backups

New backups need GnuPG with --force-aead and Python 3 with tarfile data filters.
Restore only trusted archives. Legacy OpenSSL backups have no authenticity guarantee.
Test a restore with the matching release before relying on a new backup.
The optional deploy/hive-backup units assume /opt/hive-server and a mode 0600
/etc/hive/backup.env containing HIVE_BACKUP_PASSPHRASE. Set HIVE_BACKUP_RCLONE_DEST
to verify a second encrypted copy by reading it back, and HIVE_BACKUP_HEARTBEAT_URL
to ping an HTTPS monitor on success. Allow space for staging and a second archive.
Configure retention separately on both stores. The job never deletes old backups.
