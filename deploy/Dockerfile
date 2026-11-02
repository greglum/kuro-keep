# Middleware image. Build context: the middleware directory itself (the export root), so
#   docker build --platform linux/arm64 -f deploy/Dockerfile -t middleware:dev .
# works in a clean export. Targets: `runtime` (default, last stage) and `fixtures` (local only).
#
# Every base image is pinned by tag and index digest (looked up 2026-10-29 from Docker Hub).
# The file uses no BuildKit-only syntax, so the classic builder can build it too.
# No build argument or layer holds a secret: configuration and credentials are mounted at run time.

# --- Console: portable operator UI (Vite). Output: /console/dist ---
FROM node:26.12.1-bookworm-slim@sha256:88e480776c6149ff1d098cd304f44bf18057fb5d284a3329b78162d29821e28c AS console
WORKDIR /console
COPY console/package.json console/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY console/ ./
RUN npm run build

# --- Rust workspace: the `middleware` server binary and the `fixtures` binary ---
FROM rust:1.99.1-slim-bookworm@sha256:24707e70a4f1e23d9a7b25202ec43126d28a52294b96aad5c670df1fd1f1d400 AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY crates ./crates
COPY migrations ./migrations
RUN cargo build --release --locked -p server -p fixtures \
 && install -D -m 0755 target/release/middleware /out/middleware \
 && install -D -m 0755 target/release/fixtures /out/fixtures

# --- PostgreSQL apt signing key, checked against its published fingerprint ---
FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS pgdg-key
ARG PGDG_KEY_FINGERPRINT=B97B0AFCAA1A47F044F244A07FCC7D46ACCC4CF8
# Debian bookworm versions are pinned like the PGDG ones below: when a point release replaces
# one, the build fails on purpose and the pin is updated in a reviewed change.
ARG CA_CERTIFICATES_VERSION=20250419~deb12u2
ARG CURL_VERSION=7.88.1-10+deb12u15
ARG GNUPG_VERSION=2.2.40-1.1+deb12u2
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      "ca-certificates=${CA_CERTIFICATES_VERSION}" \
      "curl=${CURL_VERSION}" \
      "gnupg=${GNUPG_VERSION}" \
 && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /tmp/pgdg.asc \
 && gpg --show-keys --with-colons /tmp/pgdg.asc | awk -F: '$1=="fpr"{print $10; exit}' > /tmp/fpr \
 && test "$(cat /tmp/fpr)" = "$PGDG_KEY_FINGERPRINT" \
 && gpg --dearmor -o /pgdg.gpg /tmp/pgdg.asc

# --- Fixtures: local OIDC issuer and deterministic model provider. Never deployed. ---
FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS fixtures
RUN groupadd --system --gid 10001 middleware \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin middleware
COPY --from=builder /out/fixtures /app/bin/fixtures
USER 10001:10001
ENTRYPOINT ["/app/bin/fixtures"]

# --- Runtime ---
FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS runtime
# pg_dump must match the PostgreSQL 17 server for `middleware backup`. PGDG versions are pinned;
# when PGDG drops one, the build fails on purpose and the pin is updated in a reviewed change.
ARG PG_CLIENT_VERSION=17.11-1.pgdg12+2
ARG LIBPQ_VERSION=18.6-1.pgdg12+2
ARG PG_COMMON_VERSION=293.pgdg12+1
ARG CA_CERTIFICATES_VERSION=20250419~deb12u2
COPY --from=pgdg-key /pgdg.gpg /usr/share/keyrings/pgdg.gpg
RUN apt-get update \
 && apt-get install -y --no-install-recommends "ca-certificates=${CA_CERTIFICATES_VERSION}" \
 && echo "deb [signed-by=/usr/share/keyrings/pgdg.gpg] https://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      "postgresql-client-17=${PG_CLIENT_VERSION}" \
      "libpq5=${LIBPQ_VERSION}" \
      "postgresql-client-common=${PG_COMMON_VERSION}" \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 middleware \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin middleware \
 && install -d -o 10001 -g 10001 -m 0750 /var/lib/middleware /var/lib/middleware/artifacts /var/lib/middleware/staging
ENV PATH=/usr/lib/postgresql/17/bin:/app/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    MIDDLEWARE_CONFIG=/etc/middleware/middleware.toml
COPY --from=builder /out/middleware /app/bin/middleware
COPY --from=console /console/dist /app/console
# Deployment files travel with the image, so a host runs compose, proxy, database init and
# backup files at the same digest as the binary (deploy/host/apply-release.sh extracts them).
COPY deploy/compose.yaml /app/deploy/runtime/compose.yaml
COPY deploy/caddy/Caddyfile /app/deploy/runtime/caddy/Caddyfile
COPY deploy/postgres/initdb/ /app/deploy/runtime/postgres/initdb/
COPY deploy/host/backup.sh /app/deploy/runtime/host/backup.sh
# Smoke check input (deploy/publish.sh build): must pass check-config with no network.
COPY deploy/middleware.example.toml /app/share/middleware.example.toml
WORKDIR /var/lib/middleware
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/app/bin/middleware"]
CMD ["serve"]
