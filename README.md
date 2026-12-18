# Kurokeep

[![Release](https://img.shields.io/badge/release-0.5.0-blue.svg)](CHANGELOG.md)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green.svg)](LICENSE-APACHE)
[![Safe Rust](https://img.shields.io/badge/unsafe__code-forbid-orange.svg)](Cargo.toml)

One Safe Rust binary and PostgreSQL to govern internal AI apps, LLM routing, read-only SQL, search, and MCP.

## Why Kurokeep?

- **Zero split-brain between AI and enterprise data:** Replaces five stitched tools (OIDC proxy, LLM gateway, MCP proxy, RAG/SQL backend, static frontend host) with one binary and PostgreSQL, without forcing a fixed chat UI.
- **Crash-safe pre-dispatch accounting:** Idempotent microdollar holds, RPM/TPM/monthly principal limits, and startup/shutdown reconciliation instead of best-effort post-response logs.
- **Auditable, low-ops footprint:** `unsafe_code = "forbid"`, linear-time guardrails, SSRF IP pinning, immutable compare-and-set frontend releases, and a local quickstart that needs no credentials.
- **Release status:** `v0.5.0` is the current release and runs as a single replica. It adds OTLP tracing, OpenAI Responses (`/v1/responses`), and Anthropic Messages (`/v1/messages`).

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

## Quickstart

You need Docker with Compose v2, Git, and free ports 8080, 9091 and 19090. Nothing else is installed, no account or API key is used, and nothing calls a paid service: sign-in, models and data are local fixtures.

```bash
git clone --branch v0.5.0 --depth 1 https://github.com/greglum/kuro-keep.git
cd kuro-keep
docker compose -f deploy/compose.quickstart.yaml up -d
```

This pulls the published `linux/amd64` or `linux/arm64` images. The first start downloads about 230 MB and took 26 seconds on a clean GitHub-hosted runner with a fast connection. Once the images are local, the stack is ready in about 20 seconds (measured 16 to 23 seconds on an Apple Silicon Mac and a GitHub-hosted runner). If you see `Building` in the output, an image could not be pulled and Compose has started the slower source build instead.

**On macOS with Colima**, clone under your home directory. Colima shares only `$HOME` with containers, so the mounted config and seed files are missing anywhere else.

Then open:

| URL | What you see |
| --- | --- |
| `http://workbench.localhost:8080` | Workbench, ready to use. Sign in as `operator-1`, then ask the fixture model a question, search the handbook or run a governed SQL query |
| `http://console.localhost:8080` | Operator console. Sign in as `operator-1`. **Operations** lists the request you just made |

The fixture model is deterministic: it repeats your prompt back as `Fixture answer: ...`. It shows routing, limits, guardrails and accounting, not model quality.

To build the same stack from source instead, add `--build`. Compiling takes about 5 minutes on a GitHub-hosted runner and can take longer on a busy laptop.

To remove everything, data included: `docker compose -f deploy/compose.quickstart.yaml down -v`.

[docs/LOCAL-DEMO.md](docs/LOCAL-DEMO.md) has a guided tour (budget refusal, redaction, failover) and the end-to-end verification suite.

### Calling the LLM gateways

In Console under **Access -> API keys**, issue a key (`kkp_...`) for the `workbench` app and `operator-1` with the `model.generate` scope. The other fixture users have no model access until you grant it. Then point OpenAI, Anthropic, or MCP clients at the gateway:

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
| `crates/egress` | Outbound endpoint validation, address policy, and DNS pinning |
| `crates/resources` | Model, vector, managed search, and SQL brokers, guardrails, prompts, threads, microdollar accounting, SSE, `/v1/*` (OpenAI and Anthropic), `/mcp` |
| `crates/server` | `kurokeep` binary and CLI (`serve`, `migrate`, `check-config`, `bootstrap-operator`, `pack`, `backup`, `verify-backup`, `load-corpus`, `app-ensure`, `release-stage`, `release-status`, `release-activate`; isolated DB/artifact restore uses `deploy/host/recovery.sh`) |
| `crates/fixtures` | Local dev/test OIDC issuer and deterministic vendor doubles |
| `console/` | Operator console and Workbench UI built with Vite + Preact |
| `migrations/` | SQLx schema migrations (`0xxx` kernel, `1xxx` access/releases, `2xxx` resources) |
| `deploy/` | Multi-arch Dockerfile, Compose stacks, Caddyfile, Helm chart, Kubernetes manifests, host pull-update scripts |
| `docs/` | Operations, recovery, local demo, and upstream MCP reference docs |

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
- `make check-invariants` verifies migration immutability, source size caps, and static security invariants
- `make check-docs` validates paths, env vars, links, and `Makefile` targets across live Markdown docs
- `make check-shell` runs `shellcheck -S warning` across deployment and CI scripts
- `make test-probes` runs offline host release/pull-update probes
- `make helm-lint` and `make compose-config` validate Helm templates and Compose configs
- `make audit` runs `cargo audit` against `.cargo/audit.toml`

## Deployment

- **Compose / VM pull-to-deploy**: Publish multi-arch OCI images via GitHub Actions (GHCR/Quay), pin by SHA-256 digest, and poll safely on hosts with `deploy/host/pull-update.sh` and systemd timers (`deploy/host/kurokeep-update.timer`). See [docs/OPERATIONS.md](docs/OPERATIONS.md).
- **Helm / Kubernetes**: Single-replica `Recreate` deployment with NetworkPolicy and PostgreSQL StatefulSet under `deploy/helm/kurokeep` or Kustomize at `deploy/kustomization.yaml`. See [deploy/kubernetes/README.md](deploy/kubernetes/README.md).
- **Backup and restore**: Digest-verified snapshot backups (`kurokeep backup`, `kurokeep verify-backup`) and isolated restore drills via `deploy/host/recovery.sh`. See [docs/RECOVERY.md](docs/RECOVERY.md).

## Documentation

- [Operations](docs/OPERATIONS.md)
- [Bedrock host-vended credentials](docs/BEDROCK-CREDENTIALS.md)
- [Recovery](docs/RECOVERY.md)
- [Local demo](docs/LOCAL-DEMO.md)
- [Upstream MCP registrations](docs/MCP-UPSTREAMS.md)

## Security, conduct, and contributing

- Security issues and vulnerability disclosures: see [SECURITY.md](SECURITY.md).
- Community standards: see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Contributing guidelines and architecture standards: see [CONTRIBUTING.md](CONTRIBUTING.md).
- Release history: see [CHANGELOG.md](CHANGELOG.md).

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.
