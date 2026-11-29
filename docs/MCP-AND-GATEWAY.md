# LLM Gateway, MCP Server, Guardrails, and Observability Guide

KuroGate pairs governed internal app hosting with a drop-in OpenAI-compatible gateway (`/v1/*`), a Streamable HTTP MCP server (`POST /mcp`), policy guardrails, versioned prompt templates, model routing aliases, and Prometheus metrics.

Every gateway call authenticates with a virtual API key (`Authorization: Bearer kgk_...`) bound to a principal and an app, and still checks the same three-way grants (`user_app_access`, `app_resource_grants`, `user_resource_grants`), corpus/document filters, and monthly microdollar budgets as app sessions.

---

## 1. OpenAI-Compatible Gateway (`/v1/*`)

Issue a key under Console -> **Access -> API keys** with `model.generate` and/or `model.embed`, then point any OpenAI SDK or HTTP client at your app or management origin:

```bash
curl https://app.example.test/v1/chat/completions \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "fixture-model",
    "messages": [{"role": "user", "content": "Summarize our quarterly policy."}],
    "stream": true,
    "stream_options": {"include_usage": true}
  }'
```

Supported routes:

- `GET /v1/models` and `GET /v1/models/{model}`: list or retrieve enabled model resources granted to the key's principal and app, plus enabled `model.generate` routing aliases whose targets are reachable by that caller (unknown or ungranted IDs answer `404`).
- `POST /v1/chat/completions`: synchronous JSON or SSE streaming (`stream: true`, `stream_options.include_usage`), reporting OpenAI `prompt_tokens_details.cached_tokens` and `completion_tokens_details.reasoning_tokens` when provided upstream (including explicit zeros, clamped to parent totals), enforcing per-key RPM/TPM limits, per-principal monthly ceilings, optional structured outputs (`response_format`: `text`, `json_object`, and bounded `json_schema` on OpenAI, vLLM, non-strict Ollama, and non-strict Gemini; Fixture, Azure, Anthropic, Cohere, Bedrock, and unsupported constraints fail closed with `400 unsupported_capability`), and optional function tool calling (`tools`, `tool_choice`, assistant `tool_calls`, and `role: "tool"` messages across OpenAI-compatible, Anthropic, Gemini, and Bedrock providers; Cohere fails closed with `400 unsupported_capability`). Input and output guardrails inspect text, tool call arguments/results, `response_format` schemas, and decoded structured JSON responses under the shared 2 MiB budget.
- `POST /v1/embeddings`: embeddings (`input` string or array, `encoding_format`: `float` or IEEE 754 little-endian `base64`, optional `dimensions` assertion), enforced by app input guardrails and attributed to `api_key_id`.

### Prompt registry binding

Bind a stored prompt template (`POST /api/v1/admin/prompts`) to a `/v1/chat/completions` call using either the `x-kurogate-prompt` header (`handbook-brief` or `handbook-brief@1`) or the request body field:

```json
{
  "model": "fixture-model",
  "kurogate": {
    "prompt_id": "handbook-brief",
    "prompt_version": 1,
    "variables": { "topic": "remote work" }
  },
  "messages": [{ "role": "user", "content": "Give three bullet points." }]
}
```

### Model Routing Aliases and Failover

Create virtual aliases under Console -> **Resources -> Routing** (or `POST /api/v1/admin/routes`):

- `failover`: attempts granted targets in declared order. Failover advances to the next granted target only when no charge can occur: admission `unavailable` (`503`) or `overloaded` (`429` concurrency/saturation; quota and budget `429` limits terminate immediately), pre-reservation `unsupported_capability` (`400`, such as missing `tools` or `response_format` support), or a pre-output stream error (`upstream_failed`, `overloaded`, or `unavailable`) with proof of no charge (`no_charge`), releasing any unused hold before retrying.
- `weighted`: selects a primary granted target proportional to its weight and falls back through remaining granted targets under the same no-charge retry rules.

Responses include `x-kurogate-model` (the resource that served the completion) and `x-kurogate-route` (when resolved via a route alias).

---

## 2. Governed Streamable HTTP MCP Server (`/mcp`)

KuroGate exposes `POST /mcp` using the Streamable HTTP transport (`mcp-protocol-version: 2025-03-26`, JSON-RPC 2.0). Preview origins always answer `404`; management and app origins require a valid bearer key (`kgk_...`).

Tools, prompts, and resources are filtered by **both** the key's scopes and the principal/app three-way grants:

- `sql.query` exposes `sql__<resource>__<operation>` tools typed from declared parameters (`text`, `int`, `bool`, `date`). Statements execute through the read-only database role and never expose SQL definitions.
- `search.query` or `vector.search` exposes `search__<resource>` tools with corpus and document visibility filtering enforced before ranking.
- `model.generate` exposes `model__<resource>` tools with input/output guardrails and microdollar billing enabled.

Quick handshake and tool discovery:

```bash
curl https://app.example.test/mcp \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

Prompt templates are exposed via `prompts/list` and `prompts/get` (readable by any valid app-bound API key for enabled global or app-scoped prompts), and sanitized resource metadata (`kurogate://<kind>/<id>` and `kurogate://corpus/<resource>/<corpus>`) via `resources/list` and `resources/read`.

---

## 3. Guardrails and Lockouts

Configure policies under Console -> **Operations -> Guardrails** (`POST /api/v1/admin/guardrails`):

- Linear-time rule types: `pii` (`ssn`, `credit_card`, `email`, `phone`, `secret_key` with Luhn verification), `prompt_injection`, and bounded `regex` patterns.
- Actions: `block`, `redact`, or `audit` on `input`, `output`, or `both` stages.
- Rolling `hit_limit` lockouts automatically block repeat offenders (`guardrail_locked`) until cleared by an operator or expiry.
- Hit logs (`GET /api/v1/admin/guardrails/hits`) record only policy/stage/action counts and never store prompt or completion text.

---

## 4. Observability and Prometheus Metrics

- **Console & API Breakdown**: `GET /api/v1/admin/usage/breakdown?days=30` aggregates requests, error counts, `p50_ms` and `p95_ms` latency percentiles, settled tokens, UTC daily rollups, and USD microdollars by resource/operation, by virtual API key (`key_prefix`), and by guardrail policy.
- **Audited CSV Export**: `POST /api/v1/admin/requests/export` and `POST /api/v1/admin/audit/export` download bounded (up to 5,000 rows), formula-injection-neutralized RFC 4180 metadata CSVs with CSRF protection and audit logging.
- **Prometheus Scrape Endpoint**: `GET /api/v1/admin/metrics` (operator session) exports `text/plain; version=0.0.4` series including `kurogate_requests_total`, `kurogate_request_duration_ms_sum`, `kurogate_request_duration_ms_count`, `kurogate_tokens_total`, `kurogate_cost_micros_total`, `kurogate_guardrail_events_total`, `kurogate_active_api_keys`, `kurogate_enabled_routes`, `kurogate_enabled_prompts`, `kurogate_stored_threads`, and `kurogate_budget_utilization_ratio`.

---

## 5. Registry Pull-to-Deploy Hosting

To try everything locally with deterministic fixture providers and zero external spend:

```bash
docker compose -f deploy/compose.quickstart.yaml up -d --build
```

For production hosts polling an OCI registry (GHCR or Quay) by signed digest, configure `deploy/host/pull-update.sh` with `deploy/host/kurogate-update.timer` and verify image digests and rollback paths as documented in [OPERATIONS.md](OPERATIONS.md).
