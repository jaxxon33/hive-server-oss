# Subscription agents: buzz-acp (the same harness as the API-key agents)
# driving the vendors' own coding CLIs through ACP. Every CLI is the vendor's
# published build, installed unmodified from the pinned lockfile or a pinned,
# checksum-verified download. No credentials are baked in: each sign-in lives
# in its own Docker volume, mounted at /login (see the `hive` script).
#
# Debian, not Alpine: the Grok Build CLI needs glibc.
FROM node@sha256:83079001d4ca6bf276035aa1c7b819b9542fc87a858a4fdc52ccc014bbf92143 AS cli
# Antigravity CLI, from Google's release manifest
# antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json
ARG AGY_URL=https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.27-6126849739325440/linux-x64/cli_linux_x64.tar.gz
ARG AGY_SHA512=10e4b681c388e020d56f25e07c1838d5dee2a23a57b2cd36bc354c02a58d212b6cbc3b0b7e713c8acd697ac1e74317abbd60aeebb6351ae21c3a158c7ecef8be
# Grok Build CLI, as its installer (x.ai/cli/unified/install.sh) fetches it; sha256 from the .sha256 beside it.
ARG GROK_VERSION=2.0.15
ARG GROK_SHA256=20ffe0ce67642d8e24092ec0e63d7ae0c3108c8aaf804f929066a63f583cf7cf
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/hive-cli
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --omit=dev --no-audit --no-fund && npm cache clean --force
RUN curl -fsSL -o /tmp/agy.tgz "$AGY_URL" \
 && echo "$AGY_SHA512  /tmp/agy.tgz" | sha512sum -c - \
 && mkdir agy && tar -xzf /tmp/agy.tgz -C agy && rm /tmp/agy.tgz && test -x agy/antigravity
RUN mkdir grok \
 && curl -fsSL -o "grok/agent-host-$GROK_VERSION" "https://x.ai/cli/unified/agent-host-$GROK_VERSION-linux-x86_64" \
 && echo "$GROK_SHA256  grok/agent-host-$GROK_VERSION" | sha256sum -c - \
 && chmod 0755 "grok/agent-host-$GROK_VERSION" && ln -s "agent-host-$GROK_VERSION" grok/grok

FROM ghcr.io/block/buzz-sprig@sha256:3a0e5878dd41cf3d175a343fb54be1a03540a1d5aedd408614d8e083f319256f AS sprig

FROM node@sha256:83079001d4ca6bf276035aa1c7b819b9542fc87a858a4fdc52ccc014bbf92143
RUN apt-get update && apt-get install -y --no-install-recommends bash ca-certificates curl git \
 && rm -rf /var/lib/apt/lists/* \
 && groupmod -n agent node && usermod -l agent -d /home/agent -m node \
 && mkdir /login && chown agent:agent /login
# sprig is one static binary that acts as buzz-acp, buzz, buzz-dev-mcp, rg and
# the git helpers, by name (as in the buzz-sprig image).
COPY --from=sprig /usr/local/bin/sprig /usr/local/bin/sprig-entrypoint /usr/local/bin/
RUN for n in buzz buzz-acp buzz-agent buzz-dev-mcp git-credential-nostr git-sign-nostr rg tree; do ln -s sprig /usr/local/bin/$n; done
COPY --from=cli /opt/hive-cli /opt/hive-cli
COPY --chmod=0555 bin/ /opt/hive/bin/
COPY --chmod=0444 lib/ /opt/hive/lib/
USER agent
WORKDIR /home/agent
ENV HOME=/home/agent PATH=/opt/hive/bin:/usr/local/bin:/usr/bin:/bin
RUN buzz-acp --help >/dev/null && hive-cli-versions
ENTRYPOINT ["/usr/local/bin/sprig-entrypoint"]
