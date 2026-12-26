> **Revisión conjunta:** antes de desplegar esta versión lee [INTEGRATION-REVIEW.md](INTEGRATION-REVIEW.md). La entrega CDN directa para media mutable se ha desactivado; hay una migración y configuración nueva.

# Clubify · Media Gateway

Gateway Rust/Axum 0.7 de almacenamiento privado en Hetzner S3, con PostgreSQL dedicado, Redis para rate limiting y origen Bunny opcional. **Revisión de código del 15-12-2026: compilación e integración pendientes de ejecutar en un entorno con Rust y los servicios.** Véase `CHANGELOG-REVIEW.md` para decisiones y limitaciones.

## Arranque y despliegue

1. Crear la base dedicada `media_gateway` y configurar Redis y un bucket S3 privado.
2. Copiar `.env.example` a `.env` y rellenar credenciales reales. `JWT_SECRET` y `MEDIA_GATEWAY_API_KEY` deben coincidir exactamente con el backend (al menos 32 bytes). `BIND_ADDRESS=127.0.0.1` en producción. No subir `.env` al repositorio.
3. `cargo run --locked` o `docker compose -f docker-compose.deploy.yml up -d --build` (Dokploy, red externa `dokploy-network`, base `postgres-media` y Redis compartido). El compose estándar acepta URLs de servicios explícitas. Las migraciones de `sql/` se aplican al arrancar; `init-db.sh` permite aplicarlas manualmente a una base ya creada con `DATABASE_URL` exportada.
4. Comprobar `GET /health/live` y `GET /health/ready`. Readiness comprueba PostgreSQL, Redis y HEAD Bucket de S3; la credencial S3 debe permitir HEAD Bucket. Solo publicar `/cdn/*` mediante el reverse proxy si se ha habilitado Bunny; no publicar las demás rutas.

## API (contrato HTTP conservado)

| Método | Ruta | Autenticación | Uso |
|---|---|---|---|
| GET | `/health`, `/health/live` | Ninguna | Proceso vivo |
| GET | `/health/ready` | Ninguna | Dependencias disponibles (200/503) |
| POST | `/media/upload` | Bearer JWT | Un único archivo multipart |
| GET/HEAD | `/media/*key` | `X-API-Key` | Descarga privada, Range individual |
| GET/HEAD | `/internal/media/*key` | `X-API-Key` | Proxy privado, Range individual |
| GET | `/media-info/*key` | `X-API-Key` | Tamaño, MIME, key y URL CDN informativa |
| GET | `/internal/uploads/*key` | `X-API-Key` | Propietario del upload |
| DELETE | `/internal/media/*key` | `X-API-Key` | Borrar objeto y propietario; purgar CDN cuando esté configurada |
| POST | `/internal/purge` | `X-API-Key` | Purgar hasta 100 claves (`{"keys":["uploads/..."]}`) |
| GET/HEAD | `/cdn/*key` | `X-CDN-Origin-Key` + activación explícita | Solo origen Bunny |
| GET | `/admin/traffic/stats` | `X-API-Key` | Estadísticas persistentes |
| POST | `/admin/traffic/reset` | `X-API-Key` | Reset destructivo de todas las cuotas históricas |

Puerto: 3004. Ejemplo upload:

```bash
curl -X POST http://127.0.0.1:3004/media/upload \
  -H "Authorization: Bearer $JWT" -F 'file=@foto.jpg;type=image/jpeg'
```

```json
{"url":"","storage_key":"uploads/1797326700/550e8400-e29b-41d4-a716-446655440000.jpg","size":123456,"mime_type":"image/jpeg","filename":"foto.jpg","media_id":null}
```

El backend conserva la responsabilidad de comprobar el propietario, registrar `media`, devolver `/api/media/{id}` y autorizar cada descarga privada. No exponer claves internas ni URLs CDN sin firmar a clientes. El nombre original se devuelve como metadato; ya no forma parte de la clave nueva. Las claves antiguas válidas no se renombran. Las claves antiguas con caracteres prohibidos requieren migración coordinada con el backend, nunca un renombrado automático a ciegas.

```bash
curl -H "X-API-Key: $MEDIA_GATEWAY_API_KEY" \
  -H 'Range: bytes=0-1023' \
  http://127.0.0.1:3004/internal/media/uploads/1797326700/550e8400-e29b-41d4-a716-446655440000.jpg
```

Se admiten rangos únicos cerrados, abiertos y de sufijo; 206 con `Content-Range`, 416 para rangos inválidos/no soportados. HEAD no consume cuota; `If-Range` devuelve el objeto completo (no se publican validadores). El backend debe reenviar Range y los encabezados de respuesta para aprovecharlo.

## Límites y tráfico

- Imágenes: 15 MiB. Vídeos: `VIDEO_MAX_UPLOAD_SIZE` (ejemplos/default de deploy 60 MiB, máximo 500 MiB). Límite multipart = mayor límite + 1 MiB. Recepción en chunks; una subida válida se mantiene en RAM, no en disco; máximo 6 simultáneas por proceso y 3 por usuario; las demás esperan hasta 30 s y después reciben 503 (429 si el tope es el del usuario). Tras 20 s, una subida con media inferior a 32 KiB/s se corta (408). Los compose fijan `mem_limit: 1g`, calculado para vídeos de 60 MiB: si subes `VIDEO_MAX_UPLOAD_SIZE`, súbelo también. Configurar RAM de contenedor y proxy en consecuencia. No se realiza transcodificación; `VIDEO_PROCESSING_ENABLED=true` se rechaza explícitamente.
- Descargas desde S3: streaming con backpressure, máximo 128 simultáneas por proceso y 32 por usuario o visitante (429 tras 5 s de espera), timeout de espera de chunks. Si el cliente no lee nada en 60 s se corta y pierde la plaza; puede seguir con `Range`. No se acumula el archivo completo en el gateway.
- PostgreSQL es fuente única de cuotas y estadísticas. Los contadores por usuario se borran a los 30 días. Cada GET reserva el tamaño de respuesta antes del GET a S3, con bloqueo transaccional entre réplicas. Las tres rutas usan el mismo control. Se contabilizan bytes **reservados**, no bytes efectivamente recibidos; cancelaciones o errores posteriores no se reembolsan. HEAD y cache hits de Bunny no consumen cuota de origen. Redis solo limita peticiones, no cuota de bytes.
- Umbrales sobre uso previo: 75% aviso por log, 90% limitación de 2 MiB/s por respuesta, 95% bloquea nuevas descargas, 100% bloquea todas las nuevas (503). Agotar la cuota diaria propia de un usuario o visitante devuelve 429. Las cuotas duras nunca se rebasan con una reserva, aunque una reserva aceptada puede cruzar el umbral del 95%. No hay notificación externa ni corte de streams ya iniciados.
- El backend puede añadir `X-Media-User-Id: <UUID>` (solo con `X-API-Key`, obtenido de la sesión verificada; nunca reenviar cabeceras del cliente). Si no lo añade, solo se aplica cuota global; Bunny no atribuye usuarios. Rate limiting de upload también por UUID autenticado.
- `TRUSTED_PROXY_IPS`: lista de IPs o redes CIDR separadas por coma. Solo quien conecta desde ellas puede aportar `X-Real-IP`, y el proxy debe sobrescribir esa cabecera. `X-Forwarded-For` se ignora. Vacío = IP del socket. Fallos de Redis devuelven 503 para rutas sujetas a rate limiting. Health y origen CDN autenticado están excluidos.
- Antes de actualizar, detener todas las réplicas antiguas. Los contadores existentes de PostgreSQL se conservan; el Redis histórico ya no se usa y expira por su TTL. Si Redis y PG antiguos discrepaban, reconciliar antes del cambio; los bytes nunca contabilizados no pueden recuperarse de este ZIP. No mezclar versiones antiguas y nuevas.

## CDN: activación segura

Por defecto `BUNNY_EDGE_AUTH_CONFIRMED=false` y la ruta `/cdn/*` responde 503 aunque tenga clave de origen. El proxy privado sigue operativo. Para habilitar, comprobar primero que Bunny valida los tokens de usuario para **cada** petición, incluidos cache hits, con expiración breve, y que no existe otro acceso al bucket/origen. Configurar caché de navegador/downstream de archivos privados como no-store en Bunny; el origen devuelve `public,max-age=300` para permitir caché del edge. Revisar la clave de caché, URL signing y purgas. Después configurar `BUNNY_CDN_URL` HTTPS, `BUNNY_ORIGIN_KEY` (32+ bytes), `BUNNY_API_KEY` y activar `BUNNY_EDGE_AUTH_CONFIRMED=true`. Este flag es una confirmación del operador, no una prueba automática de Bunny. Deshabilitar el origen no elimina entradas ya cacheadas; purgar/deshabilitar Pull Zone si procede.

DELETE con CDN configurada intenta purgar automáticamente; si falla, devuelve error y puede reintentarse (el objeto o binding pueden estar ya borrados). Para cambios de visibilidad y revocaciones, el backend debe llamar `/internal/purge`. Las métricas de entrega/egress de Bunny deben consultarse en Bunny; el gateway solo mide origen.

## Sanitización

JPEG: recorrido de scans y EOI, elimina APP/COM no necesarios, conserva orientación mínima y perfiles ICC reconocidos; PNG: CRC, dimensiones, chunks conocidos, orientación mínima y eliminación de texto/EXIF; WebP: tamaño RIFF, VP8X, orientación mínima, frames; GIF: conserva control de animación y loop estándar, elimina comentarios y extensiones no necesarias, y añade el trailer si falta. Dimensiones máximas 16384 por lado y 40 millones de píxeles, límite de 1000 frames GIF/WebP. Se descartan bytes tras EOI/IEND/trailer GIF; WebP exige longitud RIFF exacta.

**No es un decodificador completo ni garantiza ausencia absoluta de información oculta** (ICC, píxeles, streams comprimidos, etc.). No valida todos los códecs ni elimina metadatos de vídeo; los vídeos se comprueban por firma únicamente. Para privacidad estricta o formatos no confiables debe añadirse un pipeline aislado de decodificación/remux/transcodificación y pruebas. Los objetos ya almacenados no se modifican.

## Verificación

```bash
cargo test --locked
cargo clippy --locked --all-targets
cargo audit
# Solo en base de pruebas aislada: este test borra todos los contadores.
TEST_DATABASE_URL=postgres://... cargo test --locked --test traffic_postgres_test -- --ignored
```

Las pruebas cubren el lector multipart HTTP, generación real de claves, configuración, límites, IP, autenticación CDN, rangos y sanitización estructural con fixtures reales. El test PostgreSQL de concurrencia está ignorado por defecto. Ejecutar integración con S3, Redis, backend, Nitro y Bunny antes de desplegar.

`migrate.sh` copia entre buckets distintos conservando claves; requiere variables exportadas y aws-cli. Por defecto dry-run; `--apply` para copiar. No modifica la base del backend ni borra objetos. Cualquier migración de claves antiguas y limpieza de huérfanos debe reconciliarse con los registros reales del backend; no se automatiza un borrado potencialmente destructivo sin dicho contrato.
