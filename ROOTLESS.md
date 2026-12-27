# Rootless agent service pilot

This opt-in Compose overlay is for **new, disposable Linux installations**.
It leaves the regular image, socket and setup path unchanged. Use a dedicated
unprivileged account and its own rootless Docker daemon for the entire stack.
The service can control every container, volume and user-readable host path
available to that daemon. Keep other workloads and private files out of that
account.

Use the same daemon for Compose, the Hive CLI, backups and restores. Docker
images, networks and subscription volumes belong to that daemon. This pilot
does not migrate an existing installation. Keep the existing server intact.
Use a host already able to publish the required ports 80 and 443 without
elevating Docker. Tailscale socket sharing is outside this pilot.

## Review on a disposable host

1. In the dedicated login, check that the current Docker context is rootless,
   that the socket is under the login's runtime directory, and that resource
   controls are available. The runtime directory should be private to that
   account. Do not loosen socket permissions. The daemon's socket must allow
   the mapped group to connect.
2. Keep the same environment for every management command. In a fresh bundle
   set `HIVE_ROOTLESS_UID` to the numeric login UID, `DOCKER_HOST` to
   `unix:///run/user/<uid>/docker.sock` and `COMPOSE_FILE` to
   `compose.yml:compose.rootless.yml`. Leave `DOCKER_CONTEXT` unset.
   Verify `docker info --format '{{json .SecurityOptions}}'` includes
   `name=rootless`. Check `docker compose --env-file .env.example config`
   with an empty fixture `state/relay.env` before setup. Only the agent
   service should have a Docker socket, with exactly one bind from the
   dedicated runtime directory. Never post rendered configuration from a
   real installation.
3. Before adoption, exercise setup, claim, start/stop, sign-in checks,
   deletion, daemon restart, backup and restore with disposable data.
   Check owner-file access after claiming and verify the resource limits on
   an agent. Recreate the service after a socket replacement. If any check
   fails, stop the pilot. Do not substitute the system socket.

The rootless image runs as UID 10001 to read the pinned API's private owner
file through the existing read-only mount. New agent data volumes inherit
that UID from the image. An incompatible volume or daemon should fail startup.
The startup gate checks the mounted daemon before starting the service.
It cannot protect against a malicious daemon or a compromised host.

Run `bash scripts/rootless-test.sh` for offline tests of the startup gate.
