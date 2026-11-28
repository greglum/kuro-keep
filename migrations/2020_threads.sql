-- Opt-in persistent multi-turn conversation threads per app and principal.
-- Privacy-by-default: apps.store_threads defaults to false; all persisted text is
-- evaluated and redacted through input/output guardrails before storage.

ALTER TABLE apps
    ADD COLUMN store_threads boolean NOT NULL DEFAULT false,
    ADD COLUMN threads_generation bigint NOT NULL DEFAULT 0;

CREATE TABLE threads (
    id uuid PRIMARY KEY,
    app_id text NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    title text NOT NULL CHECK (char_length(title) BETWEEN 1 AND 200),
    system_prompt text,
    default_model text,
    active_turn_id uuid,
    active_turn_expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((active_turn_id IS NULL) = (active_turn_expires_at IS NULL))
);

CREATE INDEX threads_owner_updated_idx
    ON threads (app_id, principal_id, updated_at DESC, id DESC);

CREATE INDEX threads_updated_at_idx
    ON threads (updated_at);

CREATE TABLE thread_messages (
    id uuid PRIMARY KEY,
    thread_id uuid NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    parent_id uuid,
    seq integer NOT NULL CHECK (seq >= 0),
    role text NOT NULL CHECK (role IN ('user', 'assistant')),
    content text NOT NULL,
    request_id uuid,
    resource_id text,
    finish_reason text,
    input_tokens bigint CHECK (input_tokens IS NULL OR input_tokens >= 0),
    output_tokens bigint CHECK (output_tokens IS NULL OR output_tokens >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (thread_id, seq),
    UNIQUE (thread_id, id),
    CHECK (parent_id IS NULL OR parent_id <> id),
    FOREIGN KEY (thread_id, parent_id)
        REFERENCES thread_messages (thread_id, id)
        ON DELETE CASCADE
);

CREATE INDEX thread_messages_thread_seq_idx
    ON thread_messages (thread_id, seq);

CREATE INDEX thread_messages_parent_idx
    ON thread_messages (parent_id)
    WHERE parent_id IS NOT NULL;
