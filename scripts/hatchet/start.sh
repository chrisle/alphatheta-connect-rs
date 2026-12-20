#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
if [[ -z "${HATCHET_CLIENT_TOKEN:-}" ]]; then
  env_block=$(hatchet profile env --name development)
  eval "$env_block"
fi
exec pnpm run "${1:-worker}" "${@:2}"
