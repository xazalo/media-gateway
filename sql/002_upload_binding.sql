-- 002_upload_binding.sql
-- Binding between an Object Storage key and the authenticated user that
-- uploaded it. The backend consults this over the internal API
-- (GET /internal/uploads/*key, protected by X-API-Key) before storing a
-- storage_key in the `media` table: a client must not be able to point a
-- media row at somebody else's object (audit R1).

CREATE TABLE IF NOT EXISTS media_uploads (
    storage_key TEXT PRIMARY KEY,
    user_id UUID NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_media_uploads_user ON media_uploads (user_id);
