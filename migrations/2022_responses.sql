-- Opt-in persisted OpenAI Responses API (`/v1/responses`) state with per-app and
-- per-principal ownership, bounded multi-turn chaining (`chain_depth` 1..64), and
-- generation fencing (`threads_generation`) matched against `apps.threads_generation`.

CREATE TABLE responses (
    id uuid PRIMARY KEY,
    app_id text NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    api_key_id uuid REFERENCES api_keys(id) ON DELETE SET NULL,
    request_id uuid NOT NULL,
    previous_response_id uuid,
    chain_depth int NOT NULL CHECK (chain_depth BETWEEN 1 AND 64),
    threads_generation bigint NOT NULL,
    status text NOT NULL CHECK (status IN ('completed', 'incomplete', 'failed')),
    model text NOT NULL,
    resource_id text NOT NULL,
    finish_reason text,
    instructions text,
    input_items jsonb NOT NULL,
    output_items jsonb NOT NULL,
    tools jsonb NOT NULL DEFAULT '[]',
    tool_choice jsonb,
    parallel_tool_calls boolean,
    max_output_tokens int NOT NULL,
    text_format jsonb,
    reasoning jsonb,
    metadata jsonb NOT NULL DEFAULT '{}',
    usage jsonb NOT NULL,
    incomplete_details jsonb,
    error jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (previous_response_id IS NULL OR previous_response_id <> id),
    UNIQUE (app_id, principal_id, id),
    FOREIGN KEY (app_id, principal_id, previous_response_id)
        REFERENCES responses (app_id, principal_id, id)
        ON DELETE SET NULL (previous_response_id)
);

CREATE INDEX responses_owner_created_idx
    ON responses (app_id, principal_id, created_at DESC, id DESC);

CREATE INDEX responses_prev_idx
    ON responses (app_id, principal_id, previous_response_id)
    WHERE previous_response_id IS NOT NULL;

CREATE INDEX responses_created_at_idx
    ON responses (created_at);
