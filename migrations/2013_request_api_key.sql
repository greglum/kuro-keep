-- Link gateway requests and paid operations back to the originating virtual API key.
ALTER TABLE resource_requests
    ADD COLUMN api_key_id uuid REFERENCES api_keys (id) ON DELETE SET NULL;
CREATE INDEX resource_requests_api_key ON resource_requests (api_key_id, started_at DESC)
    WHERE api_key_id IS NOT NULL;
