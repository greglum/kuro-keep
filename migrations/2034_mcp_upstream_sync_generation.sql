-- Track per-upstream tool sync generations so a slow concurrent sync cannot overwrite a newer
-- catalog without advancing updated_at (which remains the operator registration patch fence).
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

ALTER TABLE mcp_upstreams ADD COLUMN sync_generation bigint NOT NULL DEFAULT 0;
