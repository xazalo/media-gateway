# Cambios aplicados · 15/12/2026

Revisión estática de la copia original, sin alterar el ZIP de entrada. Se conserva el formato de respuestas y rutas existentes, salvo las restricciones de seguridad y validación descritas aquí.

## Corregido en código

1. Límite Axum multipart configurado por ruta; 15 MiB imagen, límite real de vídeo configurable, lectura incremental, 413, rechazo de múltiples campos/archivo vacío/MIME no admitido, plazo de recepción y límite de dos uploads simultáneos.
2. Keys UUID con extensión del MIME, sin nombre original; validación de claves en rutas de lectura, info, owner, delete y purge; URL CDN con codificación por segmento.
3. Streaming S3 común a media/internal/CDN; HEAD sin cuerpo; soporte Range único y 206/416; longitud de respuesta verificada; máximo 128 streams por proceso y timeouts de S3 lectura.
4. Cuotas de las tres rutas en PostgreSQL, reserva antes de GET, bloqueo transaccional entre instancias, escrituras agrupadas, snapshot y reset transaccionales. Redis deja de ser segunda fuente de cuotas. Atribución opcional por UUID del backend autenticado. Aviso log y throttling real por respuesta.
5. Redis ConnectionManager reutilizado, ping de arranque, INCR+TTL atómico, fallo cerrado, rate limiting por usuario en upload, IP de proxy solo si autorizado explícitamente.
6. CDN deshabilitada por defecto hasta confirmación del operador; configuración valida URL/secretos/API de gestión; purga automática al borrar si está configurada, errores de purga/DB visibles y reintentables; cliente HTTP reutilizado con timeout y sin redirects.
7. JPEG: EOI/scans, límites de dimensiones, eliminación de trailing data y APP/COM, thumbnails JFIF retirados; PNG: CRC, IHDR/IDAT/IEND y selección de chunks; WebP: RIFF/VP8X, EXIF mínimo de orientación, chunks y frames; GIF: preserva loop estándar y gráficos, dimensiones y límite de frames. No recomprime.
8. Rechazo de secretos vacíos/cortos, cuotas cero/fuera de BIGINT y procesamiento de vídeo no implementado; CDN opcional coherente. Compose normal incluye API key, ambos incluyen configuración nueva y healthcheck HTTP. Docker usa --locked.
9. Errores S3 HEAD/GET distinguen 404 de fallo upstream (502) y timeout (504 donde se ha añadido). Health/live y health/ready separados.
10. README y ejemplos actualizados; init-db aplica ambas migraciones, start no arranca servicios ajenos, migrate exige --apply para copiar y no intenta cambiar registros sin esquema real. Tests de regresión reales y prueba de concurrencia PostgreSQL opcional.

## Decisiones de compatibilidad que hay que revisar antes de desplegar

- No activar Bunny hasta comprobar tokens por usuario incluso en caché, seguridad de cache key, caché downstream y purgas. El flag es una confirmación, no verificación automática. Bunny puede tener contenido ya cacheado. La URL CDN devuelta en info es metadato sin firmar; no entregar a usuarios.
- Las cuotas contabilizan reservas, no bytes reales; no reembolso tras cancelación/error. PostgreSQL serializa reservas globales para garantizar consistencia; medir rendimiento bajo carga. No ejecutar mezcla de réplicas anteriores/nuevas. Reconciliar contadores antiguos si discrepaban.
- Backend debe suministrar X-Media-User-Id verificado y reenviar Range/206 para aprovecharlos. Los JWT siguen verificando firma/caducidad; jti/token_version requieren contrato de revocación del backend, no disponible. El backend debe validar sesiones antes de reenviar uploads.
- Se preservan claves y objetos existentes; no migración automática de nombres antiguos incompatibles. No se borran huérfanos automáticamente: no se conoce qué registros del backend están confirmados. No hay cuota acumulada de almacenamiento por usuario; requiere política de producto y reconciliación.
- No se ha añadido FFmpeg ni un decodificador completo: vídeos solo firma, metadatos de vídeo sin eliminar. Imágenes estructuralmente endurecidas, no prueba de anonimización; perfiles de color/píxeles/streams pueden contener datos. Validación completa de códecs y metadatos requiere un pipeline aislado.
- El default de vídeo pasa a 60 MiB en ejemplos/deploy; valores explícitos previos de 500 MiB ahora sí se aplican, y 2 uploads grandes pueden consumir >1 GiB con buffers/allocator. Dimensionar RAM o bajar el límite. Sin transcodificación.
- Readiness requiere permiso S3 HEAD Bucket. Si la credencial no lo permite, adaptar el check a un objeto de prueba autorizado. Los checks Docker son de liveness, el readiness se monitoriza aparte.
- Los avisos son logs, no notificaciones externas. CDN cache hits no pasan por gateway; métricas de Bunny pendientes.

## Verificación realizada / pendiente

En el entorno de revisión no están instalados Rust, Cargo, Docker, Redis ni PostgreSQL, y la red del contenedor no resuelve el host de descarga de Rust. No se ha ejecutado cargo check/test/clippy/audit ni integración real. El ZIP no debe considerarse compilado ni listo para producción por esta revisión. Se han contrastado estáticamente el código y los manifiestos, añadido pruebas y verificado estructura/fixtures/archivado. Las dependencias nuevas directas futures-util y crc32fast ya estaban resueltas en el Cargo.lock original; se ha actualizado la lista del paquete raíz sin regenerar las versiones. Cargo --locked debe confirmar el lock en el entorno de build.
