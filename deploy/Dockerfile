# Kurokeep image. Build context: the repository root, so
#   docker build --platform linux/arm64 -f deploy/Dockerfile -t kurokeep:dev .
# works anywhere. Targets: `runtime` (default, last stage) and `fixtures` (local only).
#
# Every base image is pinned by tag and index digest (looked up 2026-10-29 from Docker Hub).
# The file uses no BuildKit-only syntax, so the classic builder can build it too.
# No build argument or layer holds a secret: configuration and credentials are mounted at run time.

# --- Console: portable operator UI (Vite). Output: /console/dist, and /console/workbench: the same
# source built as a release-pinned Workbench app, with its release id and pack spec. ---
FROM node:26.15.0-bookworm-slim@sha256:4a5807762790d6e489c993634938788d597859e636be4c5219f4f3690119ba2f AS console
WORKDIR /console
COPY console/package.json console/package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY console/ ./
RUN npm run build \
 && release=$(node -p "require('./package.json').version") \
 && mkdir workbench \
 && printf '%s\n' "$release" > workbench/release \
 && node -p "JSON.stringify({...require('./middleware-app.json').pack.spec, stable_paths: ['config.json']})" \
      > workbench/spec.json \
 && CONSOLE_RELEASE_BASE="/_r/$release/" npm run build -- --outDir workbench/dist --emptyOutDir \
 && printf '{"mode":"app"}\n' > workbench/dist/config.json

# --- Rust workspace: the `kurokeep` server binary and the `fixtures` binary ---
FROM rust:1.100.1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY crates ./crates
COPY migrations ./migrations
RUN cargo build --release --locked -p server -p fixtures \
 && install -D -m 0755 target/release/kurokeep /out/kurokeep \
 && install -D -m 0755 target/release/fixtures /out/fixtures

# --- Workbench release archive, packed by the binary that ships with it ---
FROM builder AS workbench
COPY --from=console /console/workbench /workbench
RUN /out/kurokeep pack /workbench/dist workbench "$(cat /workbench/release)" \
      /workbench/spec.json /workbench/workbench.tar.gz \
 && chmod 0644 /workbench/workbench.tar.gz /workbench/release

# --- Base: patched Debian and the unprivileged user, shared by both published images ---
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS base
# No PostgreSQL client: the host runs pg_dump and pg_restore in the postgres container
# (deploy/host/recovery.sh). The Debian version is pinned: when a point release replaces it, the
# build fails on purpose and the pin is updated in a reviewed change.
ARG CA_CERTIFICATES_VERSION=20250419~deb12u2
ARG GLIBC_VERSION=2.36-9+deb12u15
ARG LIBPAM_VERSION=1.5.2-6+deb12u3
ARG LIBZSTD1_VERSION=1.5.4+dfsg2-5+deb12u1
ARG SHADOW_VERSION=1:4.13.1+dfsg1-0+deb12u1
ARG UTIL_LINUX_VERSION=2.38.1-5+deb12u4
ARG ZLIB1G_VERSION=1:1.2.13.dfsg-1+deb12u1
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      "bsdutils=1:${UTIL_LINUX_VERSION}" \
      "ca-certificates=${CA_CERTIFICATES_VERSION}" \
      "libblkid1=${UTIL_LINUX_VERSION}" \
      "libc-bin=${GLIBC_VERSION}" \
      "libc6=${GLIBC_VERSION}" \
      "libmount1=${UTIL_LINUX_VERSION}" \
      "libpam-modules=${LIBPAM_VERSION}" \
      "libpam-modules-bin=${LIBPAM_VERSION}" \
      "libpam-runtime=${LIBPAM_VERSION}" \
      "libpam0g=${LIBPAM_VERSION}" \
      "libsmartcols1=${UTIL_LINUX_VERSION}" \
      "libuuid1=${UTIL_LINUX_VERSION}" \
      "libzstd1=${LIBZSTD1_VERSION}" \
      "login=${SHADOW_VERSION}" \
      "mount=${UTIL_LINUX_VERSION}" \
      "passwd=${SHADOW_VERSION}" \
      "util-linux=${UTIL_LINUX_VERSION}" \
      "util-linux-extra=${UTIL_LINUX_VERSION}" \
      "zlib1g=${ZLIB1G_VERSION}" \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 middleware \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin middleware

# --- Fixtures: local OIDC issuer and deterministic model provider for the quickstart and tests.
# Published for local use only. It carries no io.kurokeep.schema label, so hosts refuse to run it.
FROM base AS fixtures
COPY --from=builder /out/fixtures /app/bin/fixtures
USER 10001:10001
ENTRYPOINT ["/app/bin/fixtures"]

# --- Runtime ---
FROM base AS runtime
RUN install -d -o 10001 -g 10001 -m 0750 /var/lib/middleware /var/lib/middleware/artifacts /var/lib/middleware/staging
ARG OCI_REVISION=dev
ARG OCI_VERSION=0.5.0
ARG OCI_SCHEMA=dev
LABEL org.opencontainers.image.title="Kurokeep" \
      org.opencontainers.image.description="Safe Rust AI, data, and application gateway with integrated console" \
      org.opencontainers.image.source="https://github.com/greglum/kuro-keep" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.revision="${OCI_REVISION}" \
      org.opencontainers.image.version="${OCI_VERSION}" \
      io.kurokeep.schema="${OCI_SCHEMA}"
ENV PATH=/app/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    KUROKEEP_CONFIG=/etc/middleware/middleware.toml
COPY --from=builder /out/kurokeep /app/bin/kurokeep
COPY --from=console /console/dist /app/console
# Ready to publish: `kurokeep release-stage workbench /app/share/workbench.tar.gz`, then
# `release-activate` with the release id in workbench.release.
COPY --from=workbench /workbench/workbench.tar.gz /app/share/workbench.tar.gz
COPY --from=workbench /workbench/release /app/share/workbench.release
# Deployment files travel with the image, so a host runs compose, proxy, database init and
# backup files at the same digest as the binary (deploy/host/apply-release.sh extracts them).
COPY deploy/compose.yaml /app/deploy/runtime/compose.yaml
COPY deploy/caddy/Caddyfile /app/deploy/runtime/caddy/Caddyfile
COPY deploy/postgres/initdb/ /app/deploy/runtime/postgres/initdb/
COPY deploy/host/apply-release.sh deploy/host/backup.sh deploy/host/recovery.sh \
     deploy/host/recovery-copy.sh deploy/host/pull-update.sh \
     deploy/host/revocations-read.sql deploy/host/revocations-apply.sql \
     /app/deploy/runtime/host/
# Smoke check input (deploy/publish.sh build): must pass check-config with no network.
COPY deploy/middleware.example.toml /app/share/middleware.example.toml
WORKDIR /var/lib/middleware
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/app/bin/kurokeep"]
CMD ["serve"]
