# Kurokeep

[![Release target](https://img.shields.io/badge/release_target-0.5.0-blue.svg)](CHANGELOG.md)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green.svg)](LICENSE-APACHE)
[![Safe Rust](https://img.shields.io/badge/unsafe__code-forbid-orange.svg)](Cargo.toml)

One Safe Rust binary and PostgreSQL to govern internal AI apps, LLM routing, read-only SQL, search, and MCP.

## Why Kurokeep?

- **Zero split-brain between AI and enterprise data:** Replaces five stitched tools (OIDC proxy, LLM gateway, MCP proxy, RAG/SQL backend, static frontend host) with one binary and PostgreSQL, without forcing a fixed chat UI.
- **Crash-safe pre-dispatch accounting:** Idempotent microdollar holds, RPM/TPM/monthly principal limits, and startup/shutdown reconciliation instead of best-effort post-response logs.
- **Auditable, low-ops footprint:** `unsafe_code = "forbid"`, linear-time guardrails, SSRF IP pinning, immutable compare-and-set frontend releases, and a 60-second zero-credential local quickstart.
- **Release status:** The single-replica `v0.5.0` is in development. It adds OTLP tracing, OpenAI Responses (`/v1/responses`), and Anthropic Messages (`/v1/messages`). See [docs/ROADMAP.md](docs/ROADMAP.md) for upcoming upstream MCP federation and `v0.7.0+` milestones.

```
                         +-----------------------------+
                         |   TLS Edge (Host Routing)   |
                         +--------------+--------------+
                                        | Host header
         +------------------------------+------------------------------+
         v                              v                              v
 +---------------+              +---------------+              +---------------+
 | Management    |              | App Origin    |              | Preview       |
 | /api/v1/admin |              | /_mw/api/v1/* |              | /_preview/*   |
 | /auth/*       |              | /_r/<rel>/*   |              | CSP sandbox   |
 | Console UI    |              | Static SPA    |              | Read-only     |
 +-------+-------+              +-------+-------+              +---------------+
         |                              |
         +--------------+---------------+
                        | Bearer kkp_... (/v1/*, /mcp) or OIDC Session + CSRF
                        v
             +------------------------------------------+
             |   Three-Way Authorize & Quota Engine     |
             |  App Access & Resource & Key Scope Grants |
             |  RPM / TPM / Microdollar Ledger & Lock   |
             +----+----------------+---------------+----+
                  |                |               |
      +-----------+      +---------+--------+      +------------+
      v                  v                  v                   v
 +---------+      +------------+     +-------------+     +------------+
 | LLM GW  |      | Guardrails |     | Data/Search |     | MCP Server |
 | /v1/*   |      | PII/Inject |     | SQL (RO)    |     | POST /mcp  |
 | Routing |      | Structured |     | 8 Vectors + |     | sql/search |
 | Threads |      | Tool JSON  |     | Ingest/RAG  |     | model/docs |
 +---------+      +------------+     +-------------+     +------------+
```

## Core capabilities

- **Capability-based access control (`crates/kernel`, `crates/access`)**: OIDC sign-in with PKCE and encrypted sessions, CSRF protection, optional OIDC group sync, per-app and group grants, virtual API keys (`kkp_...`) with operation scopes, and fail-closed `authorize` checks on every route and call.
- **Multi-protocol LLM and MCP gateway (`crates/resources`)**: OpenAI-compatible (`/v1/models`, `/v1/models/{model}`, `/v1/chat/completions` with JSON, SSE `stream_options.include_usage`, tool calling, and structured outputs, `/v1/responses*` with opt-in stateful `apps.store_threads`, mandatory PII redaction, and self-erasure `DELETE`, `/v1/embeddings` with `float` and IEEE 754 `base64`), Anthropic Messages (`POST /v1/messages` with `x-api-key` or `Bearer` auth and Anthropic JSON/SSE), and `POST /mcp` (`2025-03-26` and `2026-07-28` Streamable HTTP tools, prompts, and sanitized `kurokeep://` metadata resources). Backed by OpenAI, Anthropic, Google Gemini, AWS Bedrock, Cohere, eight vector stores (`pgvector`, Qdrant, Chroma, Milvus, Pinecone, Weaviate, Elasticsearch, Redis), runtime document ingestion, three managed search adapters, and a read-only SQL broker (Postgres, MySQL, MSSQL).
- **Routing, guardrails, prompts, and ledger (`crates/resources`)**: Failover and weighted model routing aliases (`x-kurokeep-route` / `x-kurokeep-model`), idempotent microdollar reservations, per-key RPM/TPM limits and per-principal monthly ceilings, linear-time input/output guardrails (PII redaction, Luhn card checks, prompt-injection detection, custom regexes, metadata-only hit logs, rolling lockouts), versioned `{{var}}` prompts, opt-in conversation threads, egress SSRF guards, and crash-safe startup reconciliation.
- **Observability and console (`crates/resources`, `console/`)**: Operator usage/latency breakdowns (`/api/v1/admin/usage/breakdown`), filtered audited CSV exports, Prometheus metrics (`/api/v1/admin/metrics`), optional OpenTelemetry GenAI (`gen_ai.*`) OTLP/HTTP JSON traces and metrics with W3C `traceparent` propagation, and an integrated Vite + Preact operator console and Workbench.
- **Frontend release hosting (`crates/releases`)**: Content-addressed archive staging (`kurokeep pack`), atomic activation via compare-and-set, instant rollback, and immutable asset headers.
- **Memory safe by policy**: Workspace `unsafe_code = "forbid"`, Clippy denies `unwrap_used`, `todo`, and `dbg_macro`.

## 60-second quickstart

Run the prebuilt multi-arch OCI image (or build from local source with `--build`) alongside PostgreSQL + `pgvector` and synthetic fixture servers with zero paid credentials:

```bash
docker compose -f deploy/compose.quickstart.yaml up -d --build
```

Or run the development/E2E compose stack:

```bash
docker compose -f deploy/compose.local.yaml up --build -d
```

Once healthy:

- **Operator console**: `http://console.localhost:8080` (sign in as `operator-1` via the local fixture issuer)
- **Workbench & demo origins**: `http://workbench.localhost:8080` (once a release is uploaded/activated; the quickstart seeds the `workbench` app, grants, `facts-sql`, `docs-vector`, and `fixture-model`)
- **Fixture OIDC issuer**: `http://127.0.0.1:19090`
- **Deterministic fixture model server**: `http://127.0.0.1:9091`

See [docs/LOCAL-DEMO.md](docs/LOCAL-DEMO.md) for the full walkthrough and end-to-end verification suite.

### Calling the LLM gateways

Issue a scoped virtual API key (`kkp_...`) in Console under **Access -> API keys**, then point OpenAI, Anthropic, or MCP clients at the gateway:

```bash
# OpenAI Chat Completions
curl http://console.localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer kkp_..." \
  -H "Content-Type: application/json" \
  -d '{"model":"fixture-model","messages":[{"role":"user","content":"Hello Kurokeep"}]}'

# OpenAI Responses
curl http://console.localhost:8080/v1/responses \
  -H "Authorization: Bearer kkp_..." \
  -H "Content-Type: application/json" \
  -d '{"model":"fixture-model","input":"Hello Kurokeep","store":false}'

# Anthropic Messages
curl http://console.localhost:8080/v1/messages \
  -H "x-api-key: kkp_..." \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model":"fixture-model","max_tokens":256,"messages":[{"role":"user","content":"Hello Kurokeep"}]}'
```

## Workspace layout

| Path | Owns |
| --- | --- |
| `crates/kernel` | Config, errors, PostgreSQL pool, origin resolution, extractors, audit writer, `authorize` |
| `crates/access` | OIDC login, sessions, CSRF, group RBAC, API keys, app and grant management APIs |
| `crates/releases` | Release archive upload, validation, compare-and-set activation, static serving, egress quotas |
| `crates/resources` | Model, vector, managed search, and SQL brokers, guardrails, prompts, threads, microdollar accounting, SSE, `/v1/*` (OpenAI and Anthropic), `/mcp` |
| `crates/server` | `kurokeep` binary and CLI (`serve`, `migrate`, `check-config`, `bootstrap-operator`, `pack`, `backup`, `verify-backup`, `load-corpus`, `app-ensure`, `release-stage`, `release-status`, `release-activate`; isolated DB/artifact restore uses `deploy/host/recovery.sh`) |
| `crates/fixtures` | Local dev/test OIDC issuer and deterministic vendor doubles |
| `console/` | Operator console and Workbench UI built with Vite + Preact |
| `migrations/` | SQLx schema migrations (`0xxx` kernel, `1xxx` access/releases, `2xxx` resources) |
| `deploy/` | Multi-arch Dockerfile, Compose stacks, Caddyfile, Helm chart, Kubernetes manifests, host pull-update scripts |
| `docs/` | Architecture contracts, HTTP routes, operations runbook, recovery guide, and [roadmap](docs/ROADMAP.md) |

## Development and verification

Prerequisites:

- Rust toolchain matching `rust-toolchain.toml`
- Node matching `console/.nvmrc`
- Docker (or Colima on macOS) for PostgreSQL + `pgvector` test containers and container builds
- `shellcheck` for shell gate checks

Run the full local quality suite:

```bash
make check
```

Individual targets:

- `make fmt` formats Rust workspace code (`make fmt-check` verifies)
- `make clippy` checks strict workspace lints with warnings denied
- `make check-rustdoc` builds workspace rustdoc and fails on broken intra-doc links, as CI does
- `make test-rust` runs Rust workspace tests against an isolated throwaway `pgvector` container (supports `ARGS="-p <crate> <filter>"`)
- `make test-console` runs console `typecheck`, `lint`, `build`, and `test`
- `make check-docs` validates paths, env vars, links, and `Makefile` targets across all Markdown docs
- `make check-shell` runs `shellcheck -S warning` across deployment and CI scripts
- `make test-probes` runs offline host release/pull-update probes
- `make helm-lint` and `make compose-config` validate Helm templates and Compose configs
- `make audit` runs `cargo audit` against `.cargo/audit.toml`

## Deployment

- **Compose / VM pull-to-deploy**: Publish multi-arch OCI images via GitHub Actions (GHCR/Quay), pin by SHA-256 digest, and poll safely on hosts with `deploy/host/pull-update.sh` and systemd timers (`deploy/host/kurokeep-update.timer`). See [docs/OPERATIONS.md](docs/OPERATIONS.md).
- **Helm / Kubernetes**: Single-replica `Recreate` deployment with NetworkPolicy and PostgreSQL StatefulSet under `deploy/helm/kurokeep` or Kustomize at `deploy/kustomization.yaml`. See [deploy/kubernetes/README.md](deploy/kubernetes/README.md).
- **Backup and restore**: Digest-verified snapshot backups (`kurokeep backup`, `kurokeep verify-backup`) and isolated restore drills via `deploy/host/recovery.sh`. See [docs/RECOVERY.md](docs/RECOVERY.md).

## Documentation

Full index: [docs/README.md](docs/README.md) · AI/agent index: [llms.txt](llms.txt) · Ecosystem & future milestones: [docs/ROADMAP.md](docs/ROADMAP.md)

- [MCP and gateway guide](docs/MCP-AND-GATEWAY.md)
- [MCP protocol versions](docs/MCP-PROTOCOL-VERSIONS.md)
- [Upstream MCP registrations](docs/MCP-UPSTREAMS.md)
- [Architecture and contracts](docs/ARCHITECTURE.md)
- [HTTP routes (Management)](docs/HTTP-ROUTES.md) and [HTTP routes (App & Gateway)](docs/HTTP-ROUTES-APP.md)
- [Resources and accounting](docs/RESOURCES-AND-ACCOUNTING.md)
- [Adapters](docs/ADAPTERS.md), [Connections](docs/CONNECTIONS.md), and [Capabilities](docs/CAPABILITIES.md)
- [SQL](docs/SQL.md) and [Search](docs/SEARCH.md)
- [Operations](docs/OPERATIONS.md) and [Recovery](docs/RECOVERY.md)

## Security, conduct, and contributing

- Security issues and vulnerability disclosures: see [SECURITY.md](SECURITY.md).
- Community standards: see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Contributing guidelines and architecture standards: see [CONTRIBUTING.md](CONTRIBUTING.md).
- Release history: see [CHANGELOG.md](CHANGELOG.md).

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.
