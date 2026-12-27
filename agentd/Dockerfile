# hive-agentd image: the agent host. The only service given the Docker socket.
FROM rust:1.98-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM docker:27-cli@sha256:851f91d241214e7c6db86513b270d58776379aacc5eb9c4a87e5b47115e3065c AS docker-cli

FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2 AS runtime
COPY --from=docker-cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=build /src/target/release/hive-agentd /usr/local/bin/hive-agentd
ENV AGENTD_DATA_DIR=/data
EXPOSE 3300
ENTRYPOINT ["/usr/local/bin/hive-agentd"]

# Opt in only through compose.rootless.yml. Match the API's private state UID.
FROM runtime AS rootless
RUN install -d -m 0700 -o 10001 -g 10001 /data
COPY rootless-entrypoint.sh /usr/local/bin/rootless-entrypoint
ENV HOME=/data
USER 10001:10001
ENTRYPOINT ["/bin/sh", "/usr/local/bin/rootless-entrypoint"]

FROM runtime AS standard
