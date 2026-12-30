# Run your own Hive server

Use this guide with the versioned server bundle and Hive client. The examples
use Debian 13 on x86-64 and a hostname with trusted HTTPS.

Hive is the app; this is the server it talks to. The server holds your
messages, your agents and the AI provider keys they use. Nobody else runs it
for you: whoever controls this machine controls your Hive.

## 1. What you need

- A Linux machine that stays on: a small cloud server or a computer at home.
  x86_64 is tested; ARM is not yet. To try it on a Mac, see the README's
  macOS section.
- Docker with Compose v2 (`docker compose version` should work).
- One of these ways for your Hive client to reach it with a real certificate:
  - **A domain name** (for example `hive.example.com`) pointed at the server,
    with ports 80 and 443 open to the internet. Caddy gets the certificate
    from Let's Encrypt.
  - **Tailscale**: the server and your client on the same tailnet, with HTTPS
    certificates turned on (Tailscale admin console → DNS → HTTPS
    Certificates). Nothing has to be open to the internet. The address is the
    machine's Tailscale name, like `https://hive.tail1234.ts.net`.
    Tailscale certificates are public: the machine name and your tailnet name
    (`hive` and `tail1234` here) appear in public certificate logs that anyone
    can search. Pick a machine name you don't mind being seen.
  - A plain `http://` LAN address works for testing only. The App Store app
    will not connect to it.
- For your agents, either an API key from an AI provider (they bill you
  directly), or your own Claude, ChatGPT, Google AI or Grok plan (see
  section 5b). Agents on a plan need about 2 GB of memory each, so use a
  server with at least 4 GB.

## 2. Install

On Debian 13, install Docker Engine, the Docker CLI, Compose v2 and Buildx:

```bash
sudo apt-get update
sudo apt-get install ca-certificates curl docker.io docker-cli docker-compose docker-buildx
sudo docker compose version
```

Put the release archive and its supplied `SHA256SUMS` together. Replace the
example archive name with the name listed in `SHA256SUMS` and use your own
HTTPS address.

```bash
sha256sum -c SHA256SUMS
tar -xzf hive-server-RELEASE.tgz
cd hive-server
sudo env HIVE_PUBLIC_URL=https://hive.example.com ./setup.sh
```

The first run builds two components from source and takes several minutes.
Setup generates every password and key, starts the server and ends with:

```text
Server:      https://hive.example.com
Server key:  <64 hex characters>
Claim code:  <code>   (one use, expires in 60 minutes)
```

Keep that window open for the next step. If the code expires, run
`sudo ./claim-code.sh` for a new one. Running `./setup.sh` again is safe: it keeps
existing secrets.

Only Caddy is reachable from outside (ports 80/443). The database, storage and
agent service are on a private network.

## 3. Choose the address carefully

The address is part of your data: messages are stored under it. A backup can be
restored onto a new machine only **at the same address**, so pick a name you
can keep, and move the name when you move the server. With Tailscale, rename
the new machine to the old name.

## 4. Claim your server

Open **Settings** in Hive. Enter the exact address in **Hive backend address**
and tap **Save server address**. Under **Set up your server**, tap
**Check server setup**. Match the **Installation** key in Hive to the
**Server key** from the server terminal.

Tap **Create my signing identity**, or import a recovery key you already own.
Save the recovery key privately and select **I saved my recovery key separately**.
Enter the **First-owner claim code from your server** and tap **Claim my server**.
Wait for Hive to confirm the device is connected. If the server is claimed but
Hive still shows the setup screen, tap **Check server setup** again, then
**Connect this owner device** when it appears. After the first owner claims the
server, all claim codes stop working.

## 5. Add a provider and your first agent

In Linux Settings, select **Load agents and connections**. In the Apple
client, open **Settings → Agents…**. Under **Add an OpenAI-compatible connection**,
enter a connection ID, the provider's API base URL, and an API key if required.
Tap **Add connection**.

Under **New agent**, enter a name and day-to-day instructions. Choose the
connection, enter the exact model ID, and review the provider disclosure.
Enable **I allow this provider to process that content** if you agree. Tap
**Create agent**. If the setup is interrupted, **Resume creation** retries the
same request. Use **Authorize and start** if the agent is waiting for approval.

Create a project and add the agent. On Linux, you can also use **Add to
chosen project** from the agent's row. Open the project, start a thread,
select the agent as a recipient and send a short test message. Check that the agent replies in the
thread. An agent you stop stays stopped across server restarts.

## 5b. Use your own Claude, ChatGPT, Google or Grok plan

Instead of an API key, an agent can run the vendor's own coding app on your
own subscription: **Claude Code** (Claude plan), **Codex** (ChatGPT plan),
the **Antigravity CLI** (Google AI plan) or the **Grok Build CLI** (Grok plan).

1. In Hive's agent settings, under **Use your own subscription**, add the plan.
2. Sign in once, in this server's terminal (not in a chat):

   ```bash
   sudo ./hive login claude      # or: chatgpt, antigravity, grok
   ```

   The first run downloads the apps (about 1.5 GB). The vendor's app then
   shows a link and, for some, a code. Open the link on any device, sign in
   with **your own** account and finish there. ChatGPT may ask you to turn on
   device code sign-in in ChatGPT's security settings first. Grok asks how to
   sign in: choose **Sign in with Grok**.
3. Back in Hive, choose **Check sign-in**. It lists the models your plan
   offers. Create the agent with that connection and one of those models.

What to know:

- The sign-in stays on this server, in a Docker volume only that plan's agents
  use. Hive never reads, copies or sends it. `sudo ./hive logins` shows which
  plans are signed in; `sudo ./hive logout claude` removes one (its agents
  restart signed out, and files they kept in their container are lost).
- A plan is for one person. These agents answer only you, the owner, and
  ignore everyone else in a project. Don't share the server's owner identity.
- Usage counts against your plan's limits. On Claude plans, agent use may come
  from a separate monthly allowance.
- Backups leave sign-ins out. After a restore, run `sudo ./hive login` again.
- An agent runs its app with full control of its own container, as the API
  agents do, so it can read its own sign-in. Add an agent only to projects
  whose content you trust.

### Optional quota feed

Hive can display quota data from an account feed you operate. Set
`HIVE_USAGE_SOURCE_URL` in the server bundle's private `.env` file. For a
feed protected by a bearer token, also set `HIVE_USAGE_SOURCE_TOKEN` there.
The feed address must be reachable from the `hive-api` container.
See the [quota feed format](https://github.com/jaxxon33/hive-api-oss#optional-quota-feed).

Recreate only the API container to apply the settings:

```sh
sudo docker compose up -d hive-api
```

If the URL is blank, compatible Hive clients hide quotas and skip polling.

## 5c. Show things on a TV

Any TV, tablet or streaming stick with a web browser can show a picture or web
page from Hive.

1. On the TV, open your server's address followed by `/tv`, for example
   `https://hive.example.com/tv`. It shows a code.
2. In Hive, open **TVs**, choose **Add a display**, and type the code and a name.
3. Use **Show on TV** on a post, or send a link from the TVs screen.

Leave that page open on the TV. It can only show what you send it, and you can
remove it in Hive at any time. Pictures need a server with an `https://`
address; on a plain `http://` one, only web pages work. If your server is only on Tailscale, the TV has
to be on Tailscale too; most TVs can't be, but many tablets can.

A browser can't turn a TV on or off. See
[Displays](https://github.com/jaxxon33/hive-api-oss/blob/main/docs/DISPLAYS.md)
for the optional bridge that can.

## 6. Back up

```bash
sudo ./backup.sh
```

This writes one encrypted file to `backups/`. It holds messages, files, agent
keys, provider keys, the server key and settings, but not subscription
sign-ins (section 5b). It does not hold files an
agent wrote inside its own container (its scratch space); those start empty
after a restore. It asks for a
passphrase (12+ characters). The server pauses for about a minute.

Copy the file **and** the passphrase somewhere other than this server. Without
the passphrase the backup cannot be opened. To run it from a scheduled job, set
`HIVE_BACKUP_PASSPHRASE` in that job's environment.

## 7. Restore onto a new machine

1. Install Docker on the new machine and unpack the **same release** bundle as
   the backup (restore checks this and tells you which one it needs).
2. Point your address at the new machine. With Tailscale: install Tailscale on
   the new machine, sign it in, remove or rename the old machine, and give the
   new one the old machine's name. Restore checks this before it changes
   anything.
3. Run:

```bash
sudo ./restore.sh hive-BACKUP-TIMESTAMP.hbk
```

Restore refuses to overwrite a server that already has data. Add `--force` to
replace it. Your owner, agents, messages, files and provider keys come back,
and agents restart within a minute.

## 8. Upgrade

```bash
sudo ./upgrade.sh hive-server-NEW-RELEASE.tgz
```

Upgrade first takes a full backup (`backups/pre-upgrade-*.hbk`). It installs
the new release only if that release lists its exact component versions as
tested. If the new release fails its health check, upgrade puts the old one
back and restores the backup. Each run is recorded in `state/releases.log`.
Your settings and secrets are kept.

## Troubleshooting

| Problem | What to check |
|---|---|
| Setup says Tailscale is not running | `sudo tailscale up` on this machine; then `tailscale status` should show it |
| "Turn on HTTPS certificates" | Tailscale admin console → DNS → HTTPS Certificates |
| "This machine's Tailscale name is not …" | Use the exact name from `tailscale status` |
| "Tailscale could not issue a certificate … yet" | Tailscale's certificate service failed or is limiting your tailnet. Wait 15 minutes and run the same command again; trying repeatedly makes the wait longer |
| The app can't reach the server | The address opens in the phone's browser; for a domain, ports 80/443 are open and the name points here |
| Claim code refused | It is one-use and expires after 60 minutes: run `sudo ./claim-code.sh`. After the server has an owner, no code works |
| hive-api did not come up | `sudo docker compose logs hive-api` |
| An agent doesn't reply | `sudo docker compose logs agentd`, and the agent's own log: `sudo docker logs hive-agent-ID` (replace `ID` with the agent's container suffix) |
| Restore says wrong release | Unpack the release named in the message, restore, then upgrade |
| "not signed in to claude yet" on an agent | `sudo ./hive login claude` (or the plan named), then **Check sign-in** in Hive |
| Check sign-in says it no longer works | The plan's sign-in expired or was revoked: run `sudo ./hive login` for it again |

Never paste API keys, sign-in links or codes, backup passphrases or claim codes
into a support chat.
