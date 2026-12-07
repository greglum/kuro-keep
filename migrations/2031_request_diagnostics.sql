SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
ALTER TABLE resource_requests ADD COLUMN route_id text;
ALTER TABLE resource_requests ADD COLUMN parent_request_id uuid;
CREATE INDEX resource_requests_parent_idx ON resource_requests (parent_request_id) WHERE parent_request_id IS NOT NULL;
