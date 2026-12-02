#!/usr/bin/env bash
# Print a new one-use claim code (replaces any earlier one). Refused once claimed.
set -euo pipefail
cd "$(dirname "$0")"
if docker compose version >/dev/null 2>&1; then dc="docker compose"; else dc=docker-compose; fi
$dc exec -T hive-api hive-api setup claim-code "${1:-60}"
