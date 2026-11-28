-- Per-key sliding TPM limits and per-principal monthly app budgets.

ALTER TABLE api_keys
    ADD COLUMN tpm_limit integer
        CHECK (tpm_limit IS NULL OR (tpm_limit >= 1 AND tpm_limit <= 100000000));

CREATE TABLE principal_budgets (
    app_id text NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    token_limit bigint NOT NULL CHECK (token_limit >= 0),
    cost_limit_micros bigint CHECK (cost_limit_micros IS NULL OR cost_limit_micros >= 0),
    updated_by uuid REFERENCES principals(id),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (app_id, principal_id)
);

CREATE INDEX paid_operations_principal_period_idx
    ON paid_operations (app_id, principal_id, period)
    WHERE state IN ('settled', 'reserved', 'dispatched', 'unresolved');

CREATE INDEX resource_requests_api_key_idx
    ON resource_requests (api_key_id)
    WHERE api_key_id IS NOT NULL;
