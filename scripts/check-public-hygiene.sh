#!/usr/bin/env bash
set -euo pipefail

# Guard public OSS repo against personal agent names, hostnames, emails, and real Tailscale addresses.
PATTERN='(bumble|honey|vm130|paul@x\.net\.au|100\.[0-9]+\.[0-9]+\.[0-9]+|tail[0-9a-f]{5,}\.ts\.net)'

if git grep -n -I -i -E "$PATTERN" -- . ':!scripts/check-public-hygiene.sh'; then
  echo "ERROR: personal name, hostname, email, or Tailscale address found in public repo." >&2
  exit 1
fi

echo "check-public-hygiene: clean"
