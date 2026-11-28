# KuroGate

KuroGate is a Safe Rust middleware and AI/data gateway with an integrated Preact operator console. It unifies OIDC authentication, capability-based authorization, microdollar budget accounting, read-only SQL brokering, vector and managed search adapters, multi-provider LLM adapters, and immutable static frontend releases in one self-contained runtime.

## Core capabilities

- **Capability-based access control (`crates/kernel`, `crates/access`)**: OIDC sign-in with PKCE and encrypted sessions, CSRF protection, per-app and per-user grants, and fail-closed `authorize` checks on every route and resource call.
- **LLM & data gateway (`crates/resources`)**: OpenAI-compatible `/v1/models`, `/v1/chat/completions` (JSON + SSE streaming), and `/v1/embeddings` backed by virtual `kgk_...` API keys, alongside multi-provider model adapters (OpenAI, Anthropic, Google Gemini, AWS Bedrock, Cohere), vector stores (`pgvector`, Qdrant, Chroma, Milvus, Pinecone, Weaviate, Elasticsearch, Redis), managed search (Azure AI Search, Bedrock Knowledge Bases, Vertex AI Search), and a read-only SQL broker with lexical `SELECT`/`WITH` validation across Postgres, MySQL, and MSSQL.
- **Ledger, guardrails & safety rails (`crates/resources`)**: Idempotent microdollar reservations, per-key RPM and monthly spend ceilings, per-app and global monthly spend ceilings, input/output guardrails (PII redaction, Luhn credit card checks, prompt-injection detection, custom regexes, metadata-only hit tracking, rolling user lockouts), versioned prompt templates (`{{var}}`), private-network egress guards, and crash-safe startup reconciliation.
- **Frontend release hosting (`crates/releases`)**: Content-addressed archive staging (`kurogate pack`), atomic activation via compare-and-set, instant rollback, and immutable asset headers.
- **Operator console & workbench (`console/`)**: Built-in Vite + Preact web console for managing apps, grants, connections, resources, unresolved operations, usage, and live resource testing.
- **Memory safe by policy**: Workspace `unsafe_code = "forbid"`, Clippy denies `unwrap_used`, `todo`, and `dbg_macro`.

## 60-second quickstart

Run the prebuilt multi-arch OCI image (or build from source) with the synthetic fixture stack:

```bash
docker compose -f deploy/compose.quickstart.yaml up -d
```

Or build from local source with Docker Compose:

```bash
docker compose -f deploy/compose.local.yaml up --build -d
```

Once healthy:

- Operator console: `http://console.localhost:8080`
- Demo apps: `http://workbench.localhost:8080`, `http://portfolio.localhost:8080`
- Fixture OIDC issuer: `http://127.0.0.1:19090`
- Deterministic fixture model server: `http://127.0.0.1:9091`

See [docs/LOCAL-DEMO.md](docs/LOCAL-DEMO.md) for the full walkthrough and end-to-end verification suite.

### Calling the OpenAI-compatible gateway

Issue a scoped virtual API key (`kgk_...`) in the console under Access -> API keys, then point any OpenAI SDK or `curl` at `/v1`:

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
| `crates/access` | OIDC login, sessions, CSRF, roles, app and grant management APIs |
| `crates/releases` | Release archive upload, validation, compare-and-set activation, static serving, egress quotas |
| `crates/resources` | Model, vector, managed search, and SQL brokers, microdollar accounting, SSE, reconciliation |
| `crates/server` | `kurogate` CLI and HTTP server (`serve`, `migrate`, `check-config`, `pack`, `backup`, `restore`) |
| `crates/fixtures` | Local dev/test OIDC issuer and deterministic vendor doubles |
| `console/` | Operator console and Workbench app built with Vite + Preact |
| `migrations/` | SQLx schema migrations (`0xxx` kernel, `1xxx` access/releases, `2xxx` resources) |
| `deploy/` | Multi-arch Dockerfile, Compose stacks, Caddyfile, Helm chart, Kubernetes manifests, host pull-update scripts |
| `docs/` | Architecture contracts, HTTP routes, operations runbook, and backup/recovery guide |

## Development and verification

Prerequisites:

- Rust toolchain matching `rust-toolchain.toml`
- Node matching `console/.nvmrc`
- Docker (or Colima on macOS) for PostgreSQL + `pgvector` test containers and container builds
- `shellcheck` for shell gate checks

Run the local quality suite:

```bash
make check
```

Individual targets:

- `make test-rust` runs Rust workspace tests against an isolated throwaway `pgvector` container
- `make test-console` runs console `typecheck`, `lint`, `build`, and `test`
- `make check-docs` validates paths, env vars, links, and `Makefile` targets across all Markdown docs
- `make check-shell` runs `shellcheck -S warning` across deployment and CI scripts
- `make audit` runs `cargo audit` against `.cargo/audit.toml`

## Deployment

- **Compose / VM pull-to-deploy**: Build multi-arch images via GitHub Actions (GHCR/Quay compatible), pin by digest, and poll safely on hosts with `deploy/host/pull-update.sh` and systemd timers (`deploy/host/kurogate-update.timer`). See [docs/OPERATIONS.md](docs/OPERATIONS.md).
- **Helm / Kubernetes**: Single-replica `Recreate` deployment with NetworkPolicy and PostgreSQL StatefulSet under `deploy/helm/kurogate` or Kustomize at `deploy/kustomization.yaml`. See [deploy/kubernetes/README.md](deploy/kubernetes/README.md).
- **Backup and restore**: Digest-verified snapshot backups (`kurogate backup`, `kurogate verify-backup`) and isolated restore drills via `deploy/host/recovery.sh`. See [docs/RECOVERY.md](docs/RECOVERY.md).

## Capabilities

- **OpenAI-compatible & MCP gateway**: Virtual API keys (`kgk_...`) with `model.generate`, `model.embed`, `sql.query`, `search.query`, and `vector.search` scopes for `/v1/*` OpenAI routes and `/mcp` Streamable HTTP JSON-RPC 2.0 tool, prompt, and resource access.
- **Model routing & failover**: Priority `failover` and `weighted` routing aliases (`/api/v1/admin/routes*`) across granted model resources with automatic pre-delta fallback and `x-kurogate-model` attribution.
- **Guardrails & prompt registry**: Linear-time PII, prompt-injection, and regex policies with metadata-only hit logs and lockouts, plus versioned `{{variable}}` templates bound via header or request body.
- **Observability**: Operator per-model and per-key usage breakdowns (`/api/v1/admin/usage/breakdown`) and Prometheus text metrics (`/api/v1/admin/metrics`).

## Documentation

- [MCP and gateway guide](docs/MCP-AND-GATEWAY.md)
- [Architecture and contracts](docs/ARCHITECTURE.md)
- [HTTP routes](docs/HTTP-ROUTES.md)
- [Resources and accounting](docs/RESOURCES-AND-ACCOUNTING.md)
- [Adapters](docs/ADAPTERS.md) and [Connections](docs/CONNECTIONS.md)
- [Operations](docs/OPERATIONS.md) and [Recovery](docs/RECOVERY.md)

## Security and contributing

- Security issues and vulnerability disclosures: see [SECURITY.md](SECURITY.md).
- Contributing guidelines and architecture standards: see [CONTRIBUTING.md](CONTRIBUTING.md).
- Release history: see [CHANGELOG.md](CHANGELOG.md).

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.
