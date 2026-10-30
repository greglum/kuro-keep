-- Vector store for the vector resource: corpora, documents and chunk embeddings, plus the
-- read-only search role. Run as a superuser against the resource database. Idempotent.
-- The offline loader (`load_corpus`) writes these tables with a separate writer reference.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE SCHEMA IF NOT EXISTS vec;

CREATE TABLE IF NOT EXISTS vec.corpora (
    id                 text PRIMARY KEY,
    title              text NOT NULL,
    embedding_resource text NOT NULL,
    embedding_model    text NOT NULL,
    model_version      text NOT NULL,
    dimension          integer NOT NULL CHECK (dimension BETWEEN 1 AND 16000),
    loaded_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS vec.documents (
    corpus_id  text NOT NULL REFERENCES vec.corpora (id) ON DELETE CASCADE,
    id         text NOT NULL,
    title      text NOT NULL,
    source_ref text NOT NULL,
    visibility text NOT NULL CHECK (visibility IN ('corpus', 'restricted')),
    PRIMARY KEY (corpus_id, id)
);

-- Dimension is per corpus, so the column is untyped `vector`; the loader checks every row
-- against the corpus dimension and search filters on it.
CREATE TABLE IF NOT EXISTS vec.chunks (
    corpus_id   text NOT NULL,
    document_id text NOT NULL,
    ord         integer NOT NULL,
    content     text NOT NULL,
    embedding   vector NOT NULL,
    PRIMARY KEY (corpus_id, document_id, ord),
    FOREIGN KEY (corpus_id, document_id) REFERENCES vec.documents (corpus_id, id) ON DELETE CASCADE
);

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'mw_vector_reader') THEN
        CREATE ROLE mw_vector_reader LOGIN NOINHERIT CONNECTION LIMIT 16;
    END IF;
END $$;

ALTER ROLE mw_vector_reader SET default_transaction_read_only = on;
REVOKE ALL ON SCHEMA vec FROM PUBLIC;
GRANT USAGE ON SCHEMA vec TO mw_vector_reader;
GRANT SELECT ON vec.corpora, vec.documents, vec.chunks TO mw_vector_reader;

-- The resource database revokes CONNECT from PUBLIC, and the `vector` type lives in schema public.
DO $$
BEGIN
    EXECUTE format('GRANT CONNECT ON DATABASE %I TO mw_vector_reader', current_database());
END $$;
GRANT USAGE ON SCHEMA public TO mw_vector_reader;
