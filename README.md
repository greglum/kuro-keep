# KuroGate

KuroGate is a Safe Rust AI and data gateway with an integrated Preact operator console. It combines OIDC sign-in, capability-based authorization, microdollar budget accounting, read-only SQL brokering, vector and managed search adapters, multi-provider LLM adapters, a Streamable HTTP MCP server, and immutable static frontend releases.

## Core capabilities

- **Capability-based access control (`crates/kernel`, `crates/access`)**: OIDC sign-in with PKCE and encrypted sessions, CSRF protection, per-app and per-user grants, virtual API keys (`kgk_...`) with operation scopes, and fail-closed `authorize` checks on every route and resource call.
- **OpenAI-compatible and MCP gateway (`crates/resources`)**: `/v1/models`, `/v1/chat/completions` (JSON and SSE streaming with `stream_options.include_usage`), `/v1/embeddings`, and `POST /mcp` (MCP `2025-03-26` Streamable HTTP tools, prompts, and sanitized `kurogate://` metadata resources), backed by multi-provider model adapters (OpenAI, Anthropic, Google Gemini, AWS Bedrock, Cohere), vector stores (`pgvector`, Qdrant, Chroma, Milvus, Pinecone, Weaviate, Elasticsearch, Redis), managed search (Azure AI Search, Bedrock Knowledge Bases, Vertex AI Search), and a read-only SQL broker (`SELECT`/`WITH` across Postgres, MySQL, and MSSQL).
- **Routing, guardrails, prompts, and ledger (`crates/resources`)**: Failover and weighted model routing aliases (`x-kurogate-route` / `x-kurogate-model`), idempotent microdollar reservations, per-key RPM and monthly spend ceilings, linear-time input/output guardrails (PII redaction, Luhn credit card checks, prompt-injection detection, custom regexes, metadata-only hit logs, rolling lockouts), versioned `{{var}}` prompt templates, private-network egress guards, and crash-safe startup reconciliation.
- **Observability and console (`crates/resources`, `console/`)**: Operator per-model and per-key usage breakdowns (`/api/v1/admin/usage/breakdown`), Prometheus metrics (`/api/v1/admin/metrics`), and a built-in Vite + Preact operator console and Workbench.
- **Frontend release hosting (`crates/releases`)**: Content-addressed archive staging (`kurogate pack`), atomic activation via compare-and-set, instant rollback, and immutable asset headers.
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
