# Kurokeep Documentation Index

One Safe Rust binary and PostgreSQL to govern internal AI apps, LLM routing, read-only SQL, search, and MCP (single-replica `v0.5.0` in development). All technical documentation, contracts, runbooks, and planning guides live under `docs/`.

> Looking for an LLM/agent-friendly single index? See [llms.txt](../llms.txt) at the repository root.

## Architecture and Core Contracts

- [ARCHITECTURE.md](ARCHITECTURE.md) - Workspace crates, origins, OIDC sessions, three-way `authorize`, error codes, operations, and shutdown behavior.
- [HTTP-ROUTES.md](HTTP-ROUTES.md) - Shared request/error rules and operator management endpoints (`/api/v1/*`).
- [HTTP-ROUTES-APP.md](HTTP-ROUTES-APP.md) - App origin (`/_mw/api/v1/*`), health probes (`/healthz`, `/readyz`), OpenAI-compatible and Anthropic Messages gateways (`/v1/*`), MCP (`POST /mcp`), and preview routes (`/_preview/{token}`).
- [RESOURCES-AND-ACCOUNTING.md](RESOURCES-AND-ACCOUNTING.md) - Resource lifecycle, microdollar reservations, idempotency, budgets, concurrency, and startup/shutdown reconciliation.
- [RELEASES.md](RELEASES.md) - Static frontend archive format, upload limits, activation, rollback, security headers, and public egress metering.

## Gateway, AI Providers, and Capabilities

- [MCP-AND-GATEWAY.md](MCP-AND-GATEWAY.md) - Virtual API keys (`kkp_...`), OpenAI-compatible endpoints, prompt binding, failover/weighted routing, MCP server, guardrails, and metrics.
- [MCP-PROTOCOL-VERSIONS.md](MCP-PROTOCOL-VERSIONS.md) - How `POST /mcp` serves MCP `2025-03-26` and `2026-07-28`, and its refusal codes.
- [MCP-UPSTREAMS.md](MCP-UPSTREAMS.md) - Upstream MCP server records and operator tool discovery
- [CONNECTIONS.md](CONNECTIONS.md) - Provider connection configuration, presets, credential refs, and endpoint rules.
- [ADAPTERS.md](ADAPTERS.md) - Provider wire protocols and normalization across OpenAI, Anthropic, Gemini, Bedrock, Cohere, and adapters.
- [CAPABILITIES.md](CAPABILITIES.md) - Per-resource capability matrix (`tools`, `response_format`, `provider_options`, embeddings, decisions).
- [DECISIONS.md](DECISIONS.md) - Typed decision outputs (`label`, `score`, `json`), strict schema validation, and billing contract.
- [EGRESS.md](EGRESS.md) - Private-network SSRF protections, DNS resolution checks, and IP pinning.

## SQL and Search Brokers

- [SQL.md](SQL.md) - Read-only SQL brokering across PostgreSQL, MySQL, and SQL Server, TLS requirements, and parameter binding.
- [SQL-STATEMENTS.md](SQL-STATEMENTS.md) - Lexed statement grammar, allowed/denied SQL clauses, and row limits.
- [SEARCH.md](SEARCH.md) - Unified search contract, corpus/document ACL filters, runtime document ingestion, and ranking guarantees.
- [SEARCH-STORES.md](SEARCH-STORES.md) - Native vector store filter translation and live verification notes (Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus, Pinecone, Redis).
- [SEARCH-MANAGED.md](SEARCH-MANAGED.md) - Managed search adapters (Azure AI Search, Bedrock Knowledge Bases, Vertex AI Search).

## Operations, Recovery, and Planning

- [LOCAL-DEMO.md](LOCAL-DEMO.md) - Credential-free Docker Compose quickstart/local stack and end-to-end verification suite.
- [OPERATIONS.md](OPERATIONS.md) - Host layout, image promotions, OCI registry pull-to-deploy, backups, limits, and routine checks.
- [CONFIGURATION.md](CONFIGURATION.md) - TOML settings, `KUROKEEP_*` environment precedence, production startup guardrails, and `SecretRef` resolution.
- [OBSERVABILITY.md](OBSERVABILITY.md) - W3C Trace Context propagation, structured JSON access/error logs, and OTLP GenAI export.
- [RECOVERY.md](RECOVERY.md) - Image rollback, frontend rollback, backup recovery sets, isolated restores, and revocation reconciliation.
- [ROADMAP.md](ROADMAP.md) - Ecosystem comparison (`agentgateway`, `Bifrost`, `LiteLLM`, `ContextForge`, `Open WebUI`, and peers) and phased roadmap through `v1.0.0`.
- [MAINTENANCE-WAVE.md](MAINTENANCE-WAVE.md) - Reusable prompt for reviewing and landing pending work in bounded waves.
- [Release qualification](qualification/handoff.md) - Local latency and rollback evidence.
