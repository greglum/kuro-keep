# KuroGate

[![Version](https://img.shields.io/badge/version-0.4.0-blue.svg)](CHANGELOG.md)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green.svg)](LICENSE-APACHE)
[![Safe Rust](https://img.shields.io/badge/unsafe__code-forbid-orange.svg)](Cargo.toml)

KuroGate is a Safe Rust AI, data, and application gateway with an integrated Preact operator console. It combines OIDC + group RBAC, capability-based authorization, microdollar budget accounting, read-only SQL brokering, vector and managed search adapters, multi-provider LLM adapters, a Streamable HTTP MCP server, and immutable static frontend releases in one binary.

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
                        | Bearer kgk_... (/v1/*, /mcp) or OIDC Session + CSRF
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

- **Capability-based access control (`crates/kernel`, `crates/access`)**: OIDC sign-in with PKCE and encrypted sessions, CSRF protection, optional OIDC group sync, per-app and group grants, virtual API keys (`kgk_...`) with operation scopes, and fail-closed `authorize` checks on every route and call.
- **OpenAI-compatible and MCP gateway (`crates/resources`)**: `/v1/models`, `/v1/models/{model}`, `/v1/chat/completions` (JSON, SSE streaming with `stream_options.include_usage`, tool calling, structured outputs), `/v1/embeddings` (`float` and IEEE 754 `base64`), and `POST /mcp` (`2025-03-26` Streamable HTTP tools, prompts, and sanitized `kurogate://` metadata resources). Backed by OpenAI, Anthropic, Google Gemini, AWS Bedrock, Cohere, eight vector stores (`pgvector`, Qdrant, Chroma, Milvus, Pinecone, Weaviate, Elasticsearch, Redis), runtime document ingestion, three managed search adapters, and a read-only SQL broker (Postgres, MySQL, MSSQL).
- **Routing, guardrails, prompts, and ledger (`crates/resources`)**: Failover and weighted model routing aliases (`x-kurogate-route` / `x-kurogate-model`), idempotent microdollar reservations, per-key RPM/TPM limits and per-principal monthly ceilings, linear-time input/output guardrails (PII redaction, Luhn card checks, prompt-injection detection, custom regexes, metadata-only hit logs, rolling lockouts), versioned `{{var}}` prompts, opt-in conversation threads, egress SSRF guards, and crash-safe startup reconciliation.
- **Observability and console (`crates/resources`, `console/`)**: Operator usage/latency breakdowns (`/api/v1/admin/usage/breakdown`), filtered audited CSV exports, Prometheus metrics (`/api/v1/admin/metrics`), and an integrated Vite + Preact operator console and Workbench.
- **Frontend release hosting (`crates/releases`)**: Content-addressed archive staging (`kurogate pack`), atomic activation via compare-and-set, instant rollback, and immutable asset headers.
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

### Calling the OpenAI-compatible gateway

Issue a scoped virtual API key (`kgk_...`) in Console under **Access -> API keys**, then point any OpenAI SDK or `curl` at `/v1`:

```bash
curl http://console.localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer kgk_..." \
  -H "Content-Type: application/json" \
  -d '{"model":"fixture-model","messages":[{"role":"user","content":"Hello KuroGate"}]}'
```

## Workspace layout

| Path | Owns |
| --- | --- |
| `crates/kernel` | Config, errors, PostgreSQL pool, origin resolution, extractors, audit writer, `authorize` |
| `crates/access` | OIDC login, sessions, CSRF, group RBAC, API keys, app and grant management APIs |
| `crates/releases` | Release archive upload, validation, compare-and-set activation, static serving, egress quotas |
| `crates/resources` | Model, vector, managed search, and SQL brokers, guardrails, prompts, threads, microdollar accounting, SSE, `/v1/*`, `/mcp` |
| `crates/server` | `kurogate` binary and CLI (`serve`, `migrate`, `check-config`, `bootstrap-operator`, `pack`, `backup`, `verify-backup`, `load-corpus`, `app-ensure`, `release-stage`, `release-status`, `release-activate`; isolated DB/artifact restore uses `deploy/host/recovery.sh`) |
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
- `make test-rust` runs Rust workspace tests against an isolated throwaway `pgvector` container (supports `ARGS="-p <crate> <filter>"`)
- `make test-console` runs console `typecheck`, `lint`, `build`, and `test`
- `make check-docs` validates paths, env vars, links, and `Makefile` targets across all Markdown docs
- `make check-shell` runs `shellcheck -S warning` across deployment and CI scripts
- `make test-probes` runs offline host release/pull-update probes
- `make helm-lint` and `make compose-config` validate Helm templates and Compose configs
- `make audit` runs `cargo audit` against `.cargo/audit.toml`

## Deployment

- **Compose / VM pull-to-deploy**: Publish multi-arch OCI images via GitHub Actions (GHCR/Quay), pin by SHA-256 digest, and poll safely on hosts with `deploy/host/pull-update.sh` and systemd timers (`deploy/host/kurogate-update.timer`). See [docs/OPERATIONS.md](docs/OPERATIONS.md).
- **Helm / Kubernetes**: Single-replica `Recreate` deployment with NetworkPolicy and PostgreSQL StatefulSet under `deploy/helm/kurogate` or Kustomize at `deploy/kustomization.yaml`. See [deploy/kubernetes/README.md](deploy/kubernetes/README.md).
- **Backup and restore**: Digest-verified snapshot backups (`kurogate backup`, `kurogate verify-backup`) and isolated restore drills via `deploy/host/recovery.sh`. See [docs/RECOVERY.md](docs/RECOVERY.md).

## Documentation

Full index: [docs/README.md](docs/README.md) · AI/agent index: [llms.txt](llms.txt) · Ecosystem & future milestones: [docs/ROADMAP.md](docs/ROADMAP.md)

- [MCP and gateway guide](docs/MCP-AND-GATEWAY.md)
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
