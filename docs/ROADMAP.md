# KuroGate Product Roadmap and Ecosystem Comparison

KuroGate is a Safe Rust (`unsafe_code = "forbid"`) AI, data, and application gateway with an integrated Preact operator console. This document outlines how KuroGate compares to the broader open-source ecosystem, the architectural lessons it draws from peer gateways and platforms, and the planned milestones from `0.4.0` through `1.0.0`.

> Items below describe planned future milestones rather than guaranteed release dates or frozen APIs. Implemented behavior lives in [ARCHITECTURE.md](ARCHITECTURE.md), [HTTP-ROUTES.md](HTTP-ROUTES.md), [HTTP-ROUTES-APP.md](HTTP-ROUTES-APP.md), and [MCP-AND-GATEWAY.md](MCP-AND-GATEWAY.md).

---

## 1. What KuroGate Unifies Today (`0.4.0`)

Most teams stitch together separate tools for LLM routing, MCP tool governance, enterprise search/SQL brokering, user authentication, spend accounting, and frontend hosting. KuroGate unifies those layers in a single statically verifiable Rust binary backed by PostgreSQL:

- **Three-way fail-closed authorization**: Every app session, bearer API key (`kgk_...`), and MCP tool call enforces origin resolution, app access (`user_app_access` / `group_app_access`), resource/operation grants, and resource/app enablement (`authorize` in [ARCHITECTURE.md](ARCHITECTURE.md)).
- **Unified AI, Search, and SQL data plane**: OpenAI-compatible gateway (`/v1/models`, `/v1/models/{model}`, `/v1/chat/completions`, `/v1/embeddings`), Streamable HTTP MCP server (`POST /mcp`), app endpoints (`/_mw/api/v1/*` for `generate`, `embed`, `decide`, `sql`, `search`, `vector`, `prompts`, `threads`), eight vector stores plus pgvector runtime document ingestion, three managed search services, and a lexed read-only SQL broker (PostgreSQL, MySQL, MSSQL).
- **Idempotent microdollar accounting and linear-time guardrails**: Crash-safe pre-dispatch reservations, per-key RPM/TPM rate limits, per-principal monthly spend/token ceilings, cache/reasoning token pricing, linear-time `regex-lite` PII/Luhn/prompt-injection guardrails across text, tool JSON, and structured JSON outputs, plus metadata-only hit logs and rolling lockouts.
- **Immutable frontend hosting**: Digest-verified tar archive staging, content-addressed `/_r/<release>/` serving, compare-and-set activation, instant rollback, strict baseline CSP/security headers, isolated `/_preview/` sandboxes, and per-app public egress metering.

---

## 2. Ecosystem Landscape and Architectural Inspiration

KuroGate studies and builds upon proven ideas across the open-source AI gateway, MCP infrastructure, observability, and enterprise AI application ecosystems. Rather than following any single codebase or runtime pattern, KuroGate synthesizes strong ideas from a broad cross-section of peer projects into idiomatic, memory-safe Rust and PostgreSQL.

| Project | Runtime & Focus | Notable Ideas Shared Across the Industry | How KuroGate Complements or Differs |
| --- | --- | --- | --- |
| **agentgateway** (LF / Solo.io) | Rust proxy data plane for LLM, MCP, and A2A traffic | Zero-trust MCP/A2A routing, Cedar authorization policies, cloud-native proxy data plane | KuroGate adds built-in PostgreSQL multi-tenant accounting, read-only SQL/vector brokers, and static app release hosting in one binary |
| **Bifrost** (Maxim AI) | Go LLM and MCP gateway | Ultra-low proxy latency, semantic caching, hierarchical budgets, native MCP control plane & tool filtering | KuroGate prioritizes memory-safe Rust, crash-safe ledger reservations with reconciliation, SQL/search brokering, and integrated OIDC app hosting |
| **LiteLLM** | Python proxy and multi-provider SDK | Broadest provider matrix, virtual keys, tag/team spend tracking, configurable fallbacks | KuroGate trades long-tail Python adapters for compiled Rust predictability, pre-dispatch idempotent ledger holds, and read-only SQL/vector/release controls |
| **Portkey Gateway** | TypeScript gateway | Declarative conditional routing, retries/fallbacks, pluggable guardrails | KuroGate persists routing, guardrails, prompts, grants, and audit trails in one transactional PostgreSQL control plane with an integrated console |
| **Envoy AI Gateway** | C++ / Go on Envoy & Kubernetes Gateway API | Mesh-native traffic management, L7 routing, cloud-native rate limiting | KuroGate runs equally well on a single Docker host or Kubernetes without requiring Envoy/CRD infrastructure |
| **TensorZero** (archived Jun 2026) | Rust gateway & LLMOps platform | Type-safe inference specs, request-linked feedback collection, offline evaluation & experiment loops | Highlights the value of treating inference logs and evaluations as first-class schema concepts |
| **ContextForge** (IBM) | Python MCP federation gateway | Federating upstream MCP, REST, gRPC, and A2A backends behind virtual MCP tools and plugin pipelines | Inspires KuroGate's planned upstream MCP server federation and tool-level access governance |
| **ToolHive** (Stacklok) | Go / Kubernetes MCP lifecycle & `vMCP` | Curated MCP server lifecycle isolation and virtual MCP server composition | Complements KuroGate's single-binary identity, microdollar billing, and unified SQL/search/model tool exposure |
| **Langfuse & Helicone** | LLM observability, evals, and proxy analytics | Request tracing, prompt versioning/playgrounds, semantic caching, evaluation datasets | KuroGate includes built-in prompt versioning/diffing, Prometheus metrics, and spend/latency breakdowns while planning OTLP `gen_ai.*` export to integrate seamlessly with dedicated tracers |
| **Dify & Open WebUI** | Application workflow & chat platforms | Visual prompt/workflow iteration, workspace RAG pipelines, model + MCP chat UX | KuroGate acts as the governed security, budget, SQL/RAG, and release control plane behind custom frontend apps and Workbenches |
| **Onyx, LibreChat & AnythingLLM** | Enterprise RAG & SSO multi-provider chat workbenches | Permission-aware document connectors, OIDC/SAML enterprise team isolation, multi-model UIs | Reinforce strict server-side ACL enforcement before retrieval and OIDC group membership sync |
| **SEMOSS** | Java enterprise analytics, AI fabric & governance platform | Structured SQL engines alongside LLM/vector catalogs, strict security/audit boundaries, virtual API keys, rolling guardrail lockouts | One structured-data reference among many; shares the focus on unified SQL, model, and guardrail governance while targeting a compact Rust and PostgreSQL single-binary deployment |

### Key Gaps We Aim to Solve Better

1. **No split brain between AI and enterprise data**: Teams often run an LLM proxy in one stack, an MCP proxy in another, a RAG service in a third, and ad-hoc DB credentials in scripts. KuroGate keeps models, read-only SQL views, document/vector search, prompts, and frontend apps under one authorization and audit transaction.
2. **True crash-safe accounting**: Rather than best-effort post-response spend logging that drops usage or double-charges on timeouts and disconnects, KuroGate enforces idempotent pre-dispatch reservations and explicit operator reconciliation for unresolved streams.
3. **Zero-secret multi-origin isolation**: App runtimes, admin APIs, bearer gateways, and operator release previews run on distinct isolated origin kinds with verified baseline headers, server-side OIDC/PKCE sessions, and SSRF egress pinning.
4. **Small, auditable Rust codebase**: Strict `unsafe_code = "forbid"`, denied `unwrap_used`/`todo`/`dbg_macro`, bounded buffers everywhere, and focused modular files keep the entire platform easy for both human engineers and AI coding agents to understand and verify safely.

---

## 3. Phased Development Roadmap

### Phase 1: `v0.5.0` - Public Launch Readiness and Telemetry Parity

Focus: Clean public open-source launch, API contract consistency, and standards-based observability.

- **OpenTelemetry GenAI (`gen_ai.*`) tracing and metrics**: Emit vendor-neutral OTLP spans and histograms across chat, embeddings, decide, threads, MCP tool calls, SQL, and vector search, propagating W3C Trace Context headers so traces connect directly into Langfuse, Phoenix, Grafana Tempo, or Datadog without lock-in.
- **Prometheus counter semantics cleanup**: Separate monotonic process/cumulative counters from retention-windowed database aggregate gauges so `rate()` never encounters retention-prune drops.
- **Bedrock adapter parity**: Add response byte-cap guards, normal stop-reason validation, zero-argument tool completion handling, and strict embedding dimension verification matching Anthropic, Gemini, and OpenAI adapters.
- **Public API contract polish**: Align pagination field names (`next_cursor`), `201 Created` status codes on admin create routes, RFC 6901 body pointer usage on `.field`, and clear pre-reservation validation on managed search filters.
- **Configuration ergonomics**: Standardize public environment and config prefixes (`KUROGATE_*` with documented compatibility aliases) and ship zero-friction local quickstart and Helm single-namespace isolation.

### Phase 2: `v0.6.0` - Modern Agent Protocols (Responses API, Anthropic Messages, Upstream MCP)

Focus: First-class support for 2025-2026 agentic wire protocols so modern SDKs and coding agents work natively through KuroGate.

- **OpenAI Responses API (`POST /v1/responses`)**:
  - Stateful multi-turn conversations backed by KuroGate threads (`previous_response_id`), normalized reasoning items, structured outputs, tool calling, and SSE event streaming.
  - Full pre-dispatch idempotent reservation, PII/secret redaction before storage, and per-principal spend enforcement.
- **Native Anthropic Messages API (`POST /v1/messages`)**:
  - Allow Anthropic SDK clients, Claude Code, and compatible harnesses to point their base URL directly at KuroGate with `kgk_...` keys.
  - Bidirectional intermediate representation translating between OpenAI, Anthropic, Gemini, and Bedrock while preserving extended thinking signatures, cache-read/cache-write usage breakdowns, and typed SSE blocks.
- **Upstream MCP Server Federation and Proxy (`MCP 2025-11-25`)**:
  - Register external Streamable HTTP (and managed stdio) MCP servers as governed KuroGate resources with SSRF egress checks, OAuth 2.1 Protected Resource Metadata discovery (`RFC 9728` / `RFC 8707`), per-tool RBAC grants, strict JSON schema validation, and argument/output guardrails.
  - Support MCP `2025-11-25` asynchronous Tasks for long-running queries/ingest jobs and structured Elicitation hooks.

### Phase 3: `v0.7.0` - Cost Multipliers, Multimodal, Hybrid Search, and HA

Focus: Cutting upstream LLM spend, expanding content types, improving retrieval quality, and scaling beyond a single instance.

- **Exact and semantic response caching**:
  - Opt-in per-app/per-resource cache backed by PostgreSQL + pgvector and KuroGate's embedding adapters, scoped strictly by tenant/principal authorization context and guardrail version so cached answers never leak across grants or bypass redaction.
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

1. Check how a feature preserves KuroGate's core invariants in [AGENTS.md](../AGENTS.md) and [ARCHITECTURE.md](ARCHITECTURE.md) (`unsafe_code = "forbid"`, fail-closed authorization, bounded memory/time, SSRF pinning, and idempotent microdollar accounting).
2. Prefer clean, composable PostgreSQL schemas and focused Rust modules over plugin dynamic loading or string-interpreted DSLs.
3. Open a GitHub Issue using the feature request template describing the operational problem, security boundary, and smallest clean design.
