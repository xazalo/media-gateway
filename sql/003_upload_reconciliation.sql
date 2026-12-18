-- Existing uploads are grandfathered: never auto-retire a legacy object
-- until its references have been audited. New uploads enter reconciliation.
ALTER TABLE media_uploads ADD COLUMN IF NOT EXISTS reconcile_pending BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE media_uploads ADD COLUMN IF NOT EXISTS upload_ready BOOLEAN NOT NULL DEFAULT TRUE;
CREATE INDEX IF NOT EXISTS media_uploads_pending_idx ON media_uploads(created_at, storage_key) WHERE reconcile_pending;
