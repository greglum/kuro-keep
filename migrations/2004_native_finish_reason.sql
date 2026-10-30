-- Round 4 contract: the provider's own finish reason beside the normalized outcome. A plain token
-- (letters, digits, `_`) of at most 64 characters, never model text; null for calls without one.

ALTER TABLE resource_requests
    ADD COLUMN native_finish_reason text CHECK (native_finish_reason ~ '^[A-Za-z0-9_]{1,64}$');
