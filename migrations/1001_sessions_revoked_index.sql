-- Retention deletes sessions revoked more than a day ago in its own statement; this index serves
-- it instead of a scan of every session per batch. Only revoked rows are indexed.
CREATE INDEX sessions_revoked_at ON sessions (revoked_at) WHERE revoked_at IS NOT NULL;
