-- Releases: staged, validated, retired or rejected uploads per app. The active release is
-- apps.active_release; a release that loses activation stays 'validated' so rollback is one
-- more activation. Rejected rows keep a safe reason and never claim the release id.

CREATE TABLE releases (
    upload_id      uuid PRIMARY KEY,
    app_id         text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    release_id     text,
    state          text NOT NULL CHECK (state IN ('staged', 'validated', 'retired', 'rejected')),
    manifest       jsonb,
    file_count     integer,
    unpacked_bytes bigint,
    archive_sha256 text,
    reason         text,
    uploaded_by    uuid REFERENCES principals (id) ON DELETE SET NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    validated_at   timestamptz,
    retired_at     timestamptz,
    CHECK (state = 'rejected' OR release_id IS NOT NULL)
);
CREATE UNIQUE INDEX releases_app_release ON releases (app_id, release_id) WHERE state <> 'rejected';
CREATE INDEX releases_app_upload ON releases (app_id, upload_id DESC);

-- Anonymous static bytes served per app per UTC calendar month.
CREATE TABLE public_egress (
    app_id text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    month  date NOT NULL,
    bytes  bigint NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    PRIMARY KEY (app_id, month)
);

-- One-time preview tokens (60 s, single use) and the preview access they open (30 min).
-- Only SHA-256 hashes of the random values are stored.
CREATE TABLE preview_tokens (
    token_hash   text PRIMARY KEY,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    release_id   text NOT NULL,
    expires_at   timestamptz NOT NULL,
    used_at      timestamptz
);

CREATE TABLE preview_access (
    access_hash  text PRIMARY KEY,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    release_id   text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    expires_at   timestamptz NOT NULL
);
CREATE INDEX preview_access_release ON preview_access (release_id, expires_at);
