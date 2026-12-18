#!/usr/bin/env bash
# Copy only; does not rewrite keys, database rows or delete source objects.
set -euo pipefail
: "${S3_ENDPOINT:?Exporta S3_ENDPOINT}"
: "${S3_BUCKET:?Exporta S3_BUCKET (destino)}"
: "${OLD_S3_BUCKET:?Exporta OLD_S3_BUCKET (origen)}"
[[ "$OLD_S3_BUCKET" != "$S3_BUCKET" ]] || { echo 'Origen y destino deben ser distintos'; exit 1; }
case "${1:---dry-run}" in
  --dry-run) mode=(--dryrun);;
  --apply) mode=();;
  *) echo 'Uso: migrate.sh [--dry-run|--apply]'; exit 2;;
esac
aws s3 sync "s3://$OLD_S3_BUCKET/" "s3://$S3_BUCKET/" --endpoint-url "$S3_ENDPOINT" "${mode[@]}"
echo 'No se han modificado registros del backend ni borrado objetos. Verifica los datos antes de cambiar referencias.'
