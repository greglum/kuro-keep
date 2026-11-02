-- Retention for paid_operations and resource_requests keeps any row an idempotency record still
-- names (`NOT EXISTS (... idempotency_keys k WHERE k.request_id = ...)`); this index serves that
-- lookup instead of a scan of idempotency_keys per candidate row.
CREATE INDEX idempotency_keys_request ON idempotency_keys (request_id);
