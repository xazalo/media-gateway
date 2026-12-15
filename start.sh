#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
if [[ ! -f .env ]]; then cp .env.example .env; echo 'Edita .env con credenciales reales'; exit 1; fi
exec cargo run --locked
