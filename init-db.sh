#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
: "${DATABASE_URL:?Exporta DATABASE_URL de la base media_gateway ya creada}"
for migration in sql/*.sql; do psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f "$migration"; done
