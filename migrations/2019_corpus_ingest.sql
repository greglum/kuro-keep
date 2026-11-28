-- Durable runtime document ingestion jobs (separating embedding billing from vector persistence,
-- supporting atomic embed+settle, monotonic document generation checks, and safe resume),
-- exclusive mutable store ownership, and destination-bound document deletion tombstones.

CREATE TABLE corpus_mutable_stores (
    store_system_id BIGINT NOT NULL,
    store_database  TEXT NOT NULL,
    store_schema    TEXT NOT NULL,
    resource_id     TEXT NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    PRIMARY KEY (store_system_id, store_database, store_schema)
);

CREATE TABLE corpus_document_generations (
    resource_id TEXT NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    corpus      TEXT NOT NULL,
    document_id TEXT NOT NULL,
    generation  BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (resource_id, corpus, document_id)
);

CREATE TABLE corpus_ingest_jobs (
    request_id          UUID PRIMARY KEY REFERENCES paid_operations(request_id) ON DELETE CASCADE,
    resource_id         TEXT NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    resource_revision   INTEGER NOT NULL,
    store_system_id     BIGINT NOT NULL,
    store_database      TEXT NOT NULL,
    store_schema        TEXT NOT NULL,
    doc_generation      BIGINT NOT NULL,
    app_id              TEXT NOT NULL,
    corpus              TEXT NOT NULL,
    corpus_title        TEXT,
    embedding_resource  TEXT NOT NULL,
    embedding_model     TEXT NOT NULL,
    model_version       TEXT NOT NULL,
    dimension           INTEGER NOT NULL,
    document_id         TEXT NOT NULL,
    title               TEXT NOT NULL,
    source_ref          TEXT NOT NULL,
    visibility          TEXT NOT NULL CHECK (visibility IN ('corpus', 'restricted')),
    chunks_count        INTEGER NOT NULL CHECK (chunks_count > 0),
    state               TEXT NOT NULL CHECK (state IN ('pending', 'embedded', 'committed', 'failed')),
    pending_chunks      JSONB,
    pending_vectors     JSONB,
    usage_json          JSONB,
    error_code          TEXT,
    error_message       TEXT,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX corpus_ingest_jobs_pending_idx
    ON corpus_ingest_jobs (updated_at)
    WHERE state IN ('pending', 'embedded');

CREATE TABLE corpus_document_deletions (
    resource_id       TEXT NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    resource_revision INTEGER NOT NULL,
    store_system_id   BIGINT NOT NULL,
    store_database    TEXT NOT NULL,
    store_schema      TEXT NOT NULL,
    corpus            TEXT NOT NULL,
    document_id       TEXT NOT NULL,
    grants_removed    BIGINT NOT NULL DEFAULT 0,
    requested_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, corpus, document_id)
);
