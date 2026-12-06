# Kurokeep Product Roadmap and Ecosystem Comparison

One Safe Rust (`unsafe_code = "forbid"`) binary and PostgreSQL to govern internal AI apps, LLM routing, read-only SQL, search, and MCP, paired with an integrated Preact operator console. This document outlines how Kurokeep compares to the broader open-source ecosystem, the architectural lessons it draws from peer gateways and platforms, and the planned milestones from the single-replica `0.5.0` target through `1.0.0`.

> Items below describe planned future milestones rather than guaranteed release dates or frozen APIs. Implemented behavior lives in [ARCHITECTURE.md](ARCHITECTURE.md), [HTTP-ROUTES.md](HTTP-ROUTES.md), [HTTP-ROUTES-APP.md](HTTP-ROUTES-APP.md), and [MCP-AND-GATEWAY.md](MCP-AND-GATEWAY.md).

---

## 1. What Kurokeep Unifies Today

Most teams stitch together separate tools for LLM routing, MCP tool governance, enterprise search/SQL brokering, user authentication, spend accounting, and frontend hosting. Kurokeep unifies those layers in a single statically verifiable Rust binary backed by PostgreSQL:

- **Three-way fail-closed authorization**: Every app session, bearer API key (`kkp_...`), and MCP tool call enforces origin resolution, app access (`user_app_access` / `group_app_access`), resource/operation grants, and resource/app enablement (`authorize` in [ARCHITECTURE.md](ARCHITECTURE.md)).
- **Unified AI, Search, and SQL data plane**: OpenAI-compatible gateway (`/v1/models`, `/v1/models/{model}`, `/v1/chat/completions`, `/v1/responses`, `/v1/embeddings`), Anthropic Messages gateway (`POST /v1/messages`), Streamable HTTP MCP server (`POST /mcp`), app endpoints (`/_mw/api/v1/*` for `generate`, `embed`, `decide`, `sql`, `search`, `vector`, `prompts`, `threads`), eight vector stores plus pgvector runtime document ingestion, three managed search services, and a lexed read-only SQL broker (PostgreSQL, MySQL, MSSQL).
- **Idempotent microdollar accounting and linear-time guardrails**: Crash-safe pre-dispatch reservations, per-key RPM/TPM rate limits, per-principal monthly spend/token ceilings, cache/reasoning token pricing, linear-time `regex-lite` PII/Luhn/prompt-injection guardrails across text, tool JSON, and structured JSON outputs, plus metadata-only hit logs and rolling lockouts.
- **Immutable frontend hosting**: Digest-verified tar archive staging, content-addressed `/_r/<release>/` serving, compare-and-set activation, instant rollback, strict baseline CSP/security headers, isolated `/_preview/` sandboxes, and per-app public egress metering.

---

## 2. Ecosystem Landscape and Architectural Inspiration

Kurokeep studies and builds upon proven ideas across the open-source AI gateway, MCP infrastructure, observability, and enterprise AI application ecosystems. Rather than following any single codebase or runtime pattern, Kurokeep synthesizes strong ideas from a broad cross-section of peer projects into idiomatic, memory-safe Rust and PostgreSQL.

| Project | Runtime & Focus | Notable Ideas Shared Across the Industry | How Kurokeep Complements or Differs |
| --- | --- | --- | --- |
| **agentgateway** (LF / Solo.io) | Rust proxy data plane for LLM, MCP, and A2A traffic | Zero-trust MCP/A2A routing, Cedar authorization policies, cloud-native proxy data plane | Kurokeep adds built-in PostgreSQL multi-tenant accounting, read-only SQL/vector brokers, and static app release hosting in one binary |
| **Bifrost** (Maxim AI) | Go LLM and MCP gateway | Ultra-low proxy latency, semantic caching, hierarchical budgets, native MCP control plane & tool filtering | Kurokeep prioritizes memory-safe Rust, crash-safe ledger reservations with reconciliation, SQL/search brokering, and integrated OIDC app hosting |
| **LiteLLM** | Python proxy and multi-provider SDK | Broadest provider matrix, virtual keys, tag/team spend tracking, configurable fallbacks | Kurokeep trades long-tail Python adapters for compiled Rust predictability, pre-dispatch idempotent ledger holds, and read-only SQL/vector/release controls |
| **Portkey Gateway** | TypeScript gateway | Declarative conditional routing, retries/fallbacks, pluggable guardrails | Kurokeep persists routing, guardrails, prompts, grants, and audit trails in one transactional PostgreSQL control plane with an integrated console |
| **Envoy AI Gateway** | C++ / Go on Envoy & Kubernetes Gateway API | Mesh-native traffic management, L7 routing, cloud-native rate limiting | Kurokeep runs equally well on a single Docker host or Kubernetes without requiring Envoy/CRD infrastructure |
| **TensorZero** (archived Jun 2026) | Rust gateway & LLMOps platform | Type-safe inference specs, request-linked feedback collection, offline evaluation & experiment loops | Highlights the value of treating inference logs and evaluations as first-class schema concepts |
| **ContextForge** (IBM) | Python MCP federation gateway | Federating upstream MCP, REST, gRPC, and A2A backends behind virtual MCP tools and plugin pipelines | Inspires Kurokeep's planned upstream MCP server federation and tool-level access governance |
| **ToolHive** (Stacklok) | Go / Kubernetes MCP lifecycle & `vMCP` | Curated MCP server lifecycle isolation and virtual MCP server composition | Complements Kurokeep's single-binary identity, microdollar billing, and unified SQL/search/model tool exposure |
| **Langfuse & Helicone** | LLM observability, evals, and proxy analytics | Request tracing, prompt versioning/playgrounds, semantic caching, evaluation datasets | Kurokeep includes built-in prompt versioning/diffing, Prometheus metrics, spend/latency breakdowns, and vendor-neutral OTLP/HTTP JSON `gen_ai.*` export for external tracers |
| **Dify & Open WebUI** | Application workflow & chat platforms | Visual prompt/workflow iteration, workspace RAG pipelines, model + MCP chat UX | Kurokeep acts as the governed security, budget, SQL/RAG, and release control plane behind custom frontend apps and Workbenches |
| **Onyx, LibreChat & AnythingLLM** | Enterprise RAG & SSO multi-provider chat workbenches | Permission-aware document connectors, OIDC/SAML enterprise team isolation, multi-model UIs | Reinforce strict server-side ACL enforcement before retrieval and OIDC group membership sync |
| **SEMOSS** | Java enterprise analytics, AI fabric & governance platform | Structured SQL engines alongside LLM/vector catalogs, strict security/audit boundaries, virtual API keys, rolling guardrail lockouts | One structured-data reference among many; shares the focus on unified SQL, model, and guardrail governance while targeting a compact Rust and PostgreSQL single-binary deployment |

### Key Gaps We Aim to Solve Better

1. **No split brain between AI and enterprise data**: Teams often run an LLM proxy in one stack, an MCP proxy in another, a RAG service in a third, and ad-hoc DB credentials in scripts. Kurokeep keeps models, read-only SQL views, document/vector search, prompts, and frontend apps under one authorization and audit transaction.
2. **True crash-safe accounting**: Rather than best-effort post-response spend logging that drops usage or double-charges on timeouts and disconnects, Kurokeep enforces idempotent pre-dispatch reservations and explicit operator reconciliation for unresolved streams.
3. **Zero-secret multi-origin isolation**: App runtimes, admin APIs, bearer gateways, and operator release previews run on distinct isolated origin kinds with verified baseline headers, server-side OIDC/PKCE sessions, and SSRF egress pinning.
4. **Small, auditable Rust codebase**: Strict `unsafe_code = "forbid"`, denied `unwrap_used`/`todo`/`dbg_macro`, bounded buffers everywhere, and focused modular files keep the entire platform easy for both human engineers and AI coding agents to understand and verify safely.

---

## 3. Phased Development Roadmap

### Phase 1: `v0.5.0` - Public Launch Readiness and Telemetry Parity

Focus: Clean public open-source launch, API contract consistency, and standards-based observability.

- [x] **Bedrock adapter parity** (completed on `wave-21/pre-public-rust-and-console-hardening`): Enforces response byte caps (`stream_cap` and `embed_cap`), `NORMAL_STOP` stop-reason validation, EOF-before-stop refusal, zero-argument tool `{}` completion on `ContentBlockStop`, and strict embedding dimension plus finite-float verification.
- [x] **Public API contract polish** (completed on `wave-21/pre-public-rust-and-console-hardening`): Unified `next_cursor` pagination across paged list endpoints, `201 Created` on connection, resource, revision, and new corpus-grant creates (`200` with `changed: 0` when a corpus grant already exists), and RFC 6901 JSON body pointer `.field` usage (absent for headers, path parts, and query parameters).
- [x] **Managed search pre-reservation validation** (completed on `wave-21/pre-public-rust-and-console-hardening`): Validates Azure and Vertex filter encoding before opening a paid reservation transaction, returning `422 validation_failed` at `/filter`.
- [x] **Kurokeep rename and `KUROKEEP_*` prefix ergonomics** (completed on `wave-21/pre-public-rust-and-console-hardening`): Standardized primary connection and database secret prefixes (`env:KUROKEEP_CONN_*` and `env:KUROKEEP_*`, with legacy `env:KUROGATE_CONN_*`, `env:KUROGATE_*`, `env:MW_CONN_*`, and `env:MW_*` retained as compatibility aliases), switched newly issued virtual API keys to `kkp_...` alongside legacy `kgk_...`, and shipped the zero-credential local quickstart and single-namespace Helm chart. Kurokeep later removed the KuroGate aliases and legacy key authentication.
- [x] **Prometheus counter semantics cleanup** (completed on `wave-21/pre-public-rust-and-console-hardening`): Separated monotonic in-memory process counters (`kurokeep_*_total`, capped at 4,096 distinct series per family with `"_other"` overflow) from retained-window PostgreSQL aggregate gauges (`kurokeep_retained_*` and `kurokeep_request_duration_ms_*`) so `rate()` never encounters retention-prune drops.
- [x] **OpenTelemetry GenAI (`gen_ai.*`) tracing and metrics** (completed on `wave-21/pre-public-rust-and-console-hardening`): Emits vendor-neutral OTLP/HTTP JSON spans and cumulative histograms across model `chat`, `embeddings`, and `decide`, `thread.turn`, MCP `execute_tool`, `sql.query`, and `search.query`/`vector.search` with W3C `traceparent`/`tracestate` propagation (`crates/kernel/src/trace_context.rs`, `crates/kernel/src/telemetry_config.rs`, and `crates/resources/src/telemetry/`).

### Phase 2: `v0.6.0` - Modern Agent Protocols (Responses API, Anthropic Messages, Upstream MCP)

Focus: First-class support for 2025-2026 agentic wire protocols so modern SDKs and coding agents work natively through Kurokeep.

- [x] **OpenAI Responses API (`POST /v1/responses`)** (completed on `wave-21/pre-public-rust-and-console-hardening`):
  - `POST /v1/responses`, `GET /v1/responses/{id}`, and `DELETE /v1/responses/{id}` (`Authorization: Bearer kkp_...`) supporting normalized input/output items, tool calling, `text.format` structured outputs, capability-gated `reasoning.effort` forwarding, and JSON or SSE streaming (`reasoning.summary` items deferred). Valid `text.verbosity` values are accepted for client compatibility and have no effect on generation.
  - Opt-in stateful storage via `apps.store_threads` (stateless `store: false` remains allowed when disabled), `previous_response_id` chains bounded to `<= 64` hops with pre-dispatch chain revalidation, mandatory field-aware PII/secret storage redaction, `apps.threads_generation` fencing, self-erasure `DELETE` after opt-out, and pre-dispatch idempotent microdollar accounting (non-text image/PDF input blocks deferred to Phase 3 Multimodal).
- [x] **Native Anthropic Messages API (`POST /v1/messages`)** (completed on `wave-21/pre-public-rust-and-console-hardening`):
  - Accepts `x-api-key` or `Authorization: Bearer` (failing closed on conflicting auth headers) and returns Anthropic `{"type":"error","error":{"type","message"}}` envelopes so Anthropic SDKs and Claude Code (with `[limits]` tuned for coding-agent payloads) work with `kkp_...` keys.
  - Bidirectional translation across OpenAI-compatible, Anthropic, Gemini, and Bedrock adapters preserving `tools`/`tool_choice` and `tool_use`/`tool_result` mapping, capability-gated `thinking` config forwarding, cache/reasoning usage breakdowns, guardrails, routing failover, and JSON or typed Anthropic SSE blocks (streamed thinking blocks and non-text image/PDF blocks deferred to Phase 3 Multimodal).
- [ ] **Upstream MCP Server Federation and Proxy (`MCP 2025-11-25`)** (in progress):
  - [x] Slice 1: operator-only, audited registration of upstream endpoints (`/api/v1/admin/mcp-upstreams`) with SSRF checks and scoped secret references.
  - [x] Slice 2: one explicit, bounded, audited operator action that lists an upstream's tools (`POST /api/v1/admin/mcp-upstreams/{id}/discover`).
  - [x] Slices 3 and 4: tools pinned by SHA-256 with approval by hash (rug-pull defense), per-tool app, user and group grants, the `mcp.call` key scope, and paged `upstream__*` calls on `/mcp` behind strict schema checks, guardrails, an access check after the upstream handshake and credential echo refusal; a new endpoint clears every approval, and `POST .../sync` pins the tools ([MCP-UPSTREAMS.md](MCP-UPSTREAMS.md)).
  - Register external Streamable HTTP (and managed stdio) MCP servers as governed Kurokeep resources with SSRF egress checks, OAuth 2.1 Protected Resource Metadata discovery (`RFC 9728` / `RFC 8707`), per-tool RBAC grants, strict JSON schema validation, and argument/output guardrails.
  - Support MCP `2025-11-25` asynchronous Tasks for long-running queries/ingest jobs and structured Elicitation hooks.

### Phase 3: `v0.7.0` - Cost Multipliers, Multimodal, Hybrid Search, and HA

Focus: Cutting upstream LLM spend, expanding content types, improving retrieval quality, and scaling beyond a single instance.

- **Exact and semantic response caching**:
  - Opt-in per-app/per-resource cache backed by PostgreSQL + pgvector and Kurokeep's embedding adapters, scoped strictly by tenant/principal authorization context and guardrail version so cached answers never leak across grants or bypass redaction.
- **Provider prompt caching controls and Async Batch API**:
  - First-class cache-control breakpoints across Anthropic, OpenAI, Gemini, and Bedrock, plus `/v1/batches` job submission, ledger settlement, and status polling.
- **Multimodal and Audio support**:
  - Bounded vision/image and PDF document inputs across OpenAI, Anthropic, Gemini, and Bedrock with media size/MIME validation, plus `/v1/audio/transcriptions` and `/v1/audio/speech` metered endpoints.
- **Search and RAG depth**:
  - Optional input guardrails for search queries and runtime document ingestion chunks.
  - Hybrid sparse (PostgreSQL full-text `tsvector`) + dense (`pgvector`) retrieval with Reciprocal Rank Fusion (RRF) and optional cross-encoder reranker connections.
- **Multi-replica horizontal scaling**:
  - PostgreSQL advisory/lease or Redis-backed distributed RPM/TPM buckets, shared active-concurrency slots, cluster-safe manifest invalidation notifications, and leader-elected hourly retention pruning and orphan reconciliation.

### Phase 4: `v0.8.0` - GitOps, Policy Engine, Evaluations, and Enterprise Lifecycle

Focus: Zero-click declarative automation, compliance, and closed-loop prompt/model evaluation.

- **Declarative GitOps sync**:
  - Idempotent config diff and apply CLI/API for connections, resources, routing aliases, guardrail policies, prompts, groups, and budgets with secret references resolved strictly via runtime files or environment variables.
- **Signed lifecycle webhooks**:
  - SSRF-checked, HMAC-SHA256 signed webhook deliveries for budget utilization thresholds (80% / 100%), guardrail lockouts, unresolved paid operations, and activation events.
- **Built-in evaluation and feedback loop**:
  - Opt-in request-linked thumbs/numeric scores and offline Console evaluation runs comparing prompt revisions or routing models side by side across golden test sets before promotion.
- **SCIM 2.0 and fine-grained ABAC**:
  - Standard SCIM 2.0 group and user deprovisioning complementing OIDC login, plus attribute-based policy expressions alongside three-way RBAC grants and structured OTLP/SIEM audit export streams.
- **Agent-to-Agent (A2A) governance (exploratory)**:
  - Discovery and policy mediation for authenticated cross-agent task handoffs where upstream MCP federation is not sufficient.

### Phase 5: `v1.0.0` - Contract Freeze and Developer Ecosystem

- **Frozen v1 HTTP, MCP, CLI, and schema contracts** with explicit deprecation guarantees.
- **Lightweight typed client SDKs** (TypeScript and Python) for app-origin `/_mw/api/v1/*` and Workbench integrations.
- **OpenTofu / Terraform provider** wrapping operator admin APIs cleanly.
- **Published reproducible benchmark suite** comparing gateway latency overhead (`p50`/`p95`/`p99`), memory footprint, and throughput under streaming and guardrail workloads.
- **Independent third-party security audit** published alongside the `v1.0.0` release.

---

## 4. Contributing Ideas

Before proposing major new capabilities:

1. Check how a feature preserves Kurokeep's core invariants in [AGENTS.md](../AGENTS.md) and [ARCHITECTURE.md](ARCHITECTURE.md) (`unsafe_code = "forbid"`, fail-closed authorization, bounded memory/time, SSRF pinning, and idempotent microdollar accounting).
2. Prefer clean, composable PostgreSQL schemas and focused Rust modules over plugin dynamic loading or string-interpreted DSLs.
3. Open a GitHub Issue using the feature request template describing the operational problem, security boundary, and smallest clean design.
