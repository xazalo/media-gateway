#!/bin/sh
set -e

# Validación de variables obligatorias antes de arrancar el servicio.
# Esto asegura que el contenedor falle ANTES de ejecutarse si falta algo crítico,
# no después de arrancar y mostrar errores en los logs.

missing=0

check_var() {
    value="${1:-}"
    name="$2"
    
    if [ -z "$value" ]; then
        echo "❌ ERROR: $name is required but not set or empty" >&2
        missing=1
    fi
}

# Variables críticas de red y configuración base
check_var "$HOST" "HOST"
check_var "$PORT" "PORT"
check_var "$RUST_LOG" "RUST_LOG"

# Variables de datos (obligatorias)
check_var "$DATABASE_URL" "DATABASE_URL"
check_var "$REDIS_URL" "REDIS_URL"
check_var "$JWT_SECRET" "JWT_SECRET"
check_var "$MEDIA_GATEWAY_API_KEY" "MEDIA_GATEWAY_API_KEY"
check_var "$BACKEND_INTERNAL_URL" "BACKEND_INTERNAL_URL"

# Hetzner Object Storage (obligatorias)
check_var "$S3_ENDPOINT" "S3_ENDPOINT"
check_var "$S3_BUCKET" "S3_BUCKET"
check_var "$S3_REGION" "S3_REGION"
check_var "$S3_ACCESS_KEY" "S3_ACCESS_KEY"
check_var "$S3_SECRET_KEY" "S3_SECRET_KEY"

# Límites de tráfico (tienen defaults en docker-compose, pero validamos por seguridad)
check_var "$TRAFFIC_MAX_DAILY_BYTES" "TRAFFIC_MAX_DAILY_BYTES"
check_var "$TRAFFIC_MAX_MONTHLY_BYTES" "TRAFFIC_MAX_MONTHLY_BYTES"
check_var "$TRAFFIC_MAX_DAILY_DOWNLOADS" "TRAFFIC_MAX_DAILY_DOWNLOADS"
check_var "$TRAFFIC_MAX_USER_DAILY_BYTES" "TRAFFIC_MAX_USER_DAILY_BYTES"
check_var "$TRAFFIC_MAX_USER_DAILY_DOWNLOADS" "TRAFFIC_MAX_USER_DAILY_DOWNLOADS"
check_var "$TRAFFIC_MAX_REQUESTS_PER_HOUR" "TRAFFIC_MAX_REQUESTS_PER_HOUR"

# Video processing (tiene defaults en docker-compose, pero validamos por seguridad)
check_var "$VIDEO_PROCESSING_ENABLED" "VIDEO_PROCESSING_ENABLED"
check_var "$VIDEO_MAX_UPLOAD_SIZE" "VIDEO_MAX_UPLOAD_SIZE"
check_var "$VIDEO_QUALITIES" "VIDEO_QUALITIES"

# Variables OPCIONALES - NO se validan aquí:
# - BUNNY_CDN_URL (opcional, vacío = no CDN)
# - BUNNY_EDGE_AUTH_CONFIRMED (opcional, default false)
# - TRUSTED_PROXY_IPS (opcional, vacío = IP del socket)
# - BUNNY_ORIGIN_KEY (opcional, vacío = origen CDN desactivado)
# - BUNNY_API_KEY (opcional, vacío = purga desactivada)

# Referencias de OpenBao que Dokploy no resolvió, en cualquier variable (también
# las opcionales). Solo se muestra el nombre: el valor puede llevar secretos.
for name in $(env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*${\{1,2\}vault.*/\1/p'); do
    echo "❌ ERROR: $name contains an unresolved OpenBao reference" >&2
    echo "   Dokploy no la resolvió: comprueba que existe en OpenBao y el nombre del proveedor." >&2
    missing=1
done

if [ "$missing" -eq 1 ]; then
    echo "" >&2
    echo "═══════════════════════════════════════════════════════════" >&2
    echo "FATAL: Missing or invalid environment variables." >&2
    echo "El contenedor no puede arrancar hasta corregirlas." >&2
    echo "═══════════════════════════════════════════════════════════" >&2
    exit 1
fi

# Si todo está bien, ejecutar el binario
exec "$@"
