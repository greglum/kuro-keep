# LLM Gateway, MCP Server, Guardrails, and Observability Guide

Kurokeep pairs governed internal app hosting with OpenAI-compatible (`/v1/chat/completions`, `/v1/embeddings`, `/v1/responses*`, `/v1/models*`) and Anthropic Messages (`/v1/messages`) gateways, a Streamable HTTP MCP server (`POST /mcp`), policy guardrails, versioned prompt templates, model routing aliases, and Prometheus metrics.

Every gateway call authenticates with a virtual API key (`Authorization: Bearer kkp_...`) bound to a principal and an app, and enforces the same three-way grants (`user_app_access`, `app_resource_grants`, `user_resource_grants`), corpus/document filters, and monthly microdollar budgets as app sessions. `/v1/messages` also accepts `x-api-key`.

---

## 1. OpenAI-Compatible and Responses Gateways (`/v1/*`)

Issue a key under Console -> **Access -> API keys** with `model.generate` and/or `model.embed`, then point any OpenAI SDK or HTTP client at your app or management origin:

```bash
curl https://app.example.test/v1/chat/completions \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "<model-resource-id>",
    "messages": [{"role": "user", "content": "Summarize our quarterly policy."}],
    "stream": true,
    "stream_options": {"include_usage": true}
  }'
```

Supported OpenAI-compatible routes:

- `GET /v1/models` and `GET /v1/models/{model}`: list or retrieve enabled model resources granted to the key's principal and app, plus enabled `model.generate` routing aliases whose targets are reachable by that caller (unknown or ungranted IDs answer `404`).
- `POST /v1/chat/completions`: synchronous JSON or SSE streaming (`stream: true`, `stream_options.include_usage`), reporting OpenAI `prompt_tokens_details.cached_tokens` and `completion_tokens_details.reasoning_tokens` when provided upstream (including explicit zeros, clamped to parent totals), enforcing per-key RPM/TPM limits, per-principal monthly ceilings, optional structured outputs (`response_format`: `text`, `json_object`, and bounded `json_schema` on OpenAI, vLLM, non-strict Ollama, and non-strict Gemini; Fixture, Azure, Anthropic, Cohere, Bedrock, and unsupported constraints fail closed with `400 unsupported_capability`), and optional function tool calling (`tools`, `tool_choice`, assistant `tool_calls`, and `role: "tool"` messages across OpenAI-compatible, Anthropic, Gemini, and Bedrock providers; Cohere fails closed with `400 unsupported_capability`). Input and output guardrails inspect text, tool call arguments/results, tool call IDs, `response_format` schemas, and decoded structured JSON responses under the shared 2 MiB budget.
- `POST /v1/responses`, `GET /v1/responses/{id}`, and `DELETE /v1/responses/{id}`: OpenAI Responses API endpoints (`model.generate` scope) detailed below.
- `POST /v1/embeddings`: embeddings (`input` string or array, `encoding_format`: `float` or IEEE 754 little-endian `base64`, optional `dimensions` assertion), enforced by app input guardrails and attributed to `api_key_id`.

### OpenAI Responses API (`/v1/responses`)

Point OpenAI Responses SDK clients at `/v1/responses` using `Authorization: Bearer $API_KEY`:

```bash
curl https://app.example.test/v1/responses \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "<model-resource-id>",
    "input": "Summarize our quarterly policy.",
    "store": false
  }'
```

The Responses gateway accepts text `input` or structured input items, optional `instructions` (scoped strictly to the current turn and never carried across `previous_response_id`), function `tools` / `tool_choice` / `parallel_tool_calls`, `text.format` structured outputs, capability-gated `reasoning.effort` forwarding (`reasoning.summary` streaming items are rejected with `unsupported_option`), default `max_output_tokens` equal to `[limits].model_max_output_tokens`, and synchronous JSON or SSE event streaming (`stream: true`). Valid `text.verbosity` values are accepted for client compatibility and have no effect on generation. Completed `usage` objects always include `input_tokens_details` and `output_tokens_details`. A `function_call` item carries an optional `extra_content.google.thought_signature` when the provider signed the call. `previous_response_id` continuations send it back for you when the resource that produced the stored response serves the turn, and omit it for any other resource; clients that echo items in `input` must echo it unchanged (same limits as Chat Completions). Failed streams emit `response.failed` and are not persisted for `GET /v1/responses/{id}`. Non-text image and PDF input blocks fail closed and are deferred to Phase 3 Multimodal. Matching `Idempotency-Key` replays return `200 {"duplicate": true, "request_id": "...", "billing_state": "..."}` across all model gateway routes instead of re-emitting cached completions; mismatched request bodies or `stream` modes return `409`.

Stateful persistence follows Kurokeep's privacy-by-default rules:

- **Opt-in stateful storage**: Persisting responses requires `apps.store_threads = true` (default `false`, toggled under Console -> **Apps** or `PATCH /api/v1/admin/apps/{app}`). Requests with `store: false` work statelessly even when `store_threads` is disabled; setting `store: true` or passing `previous_response_id` when disabled fails closed with `403`. Continuation chains also revalidate consent, generation, and ancestor rows right before upstream dispatch.
- **Bounded continuation chains**: `previous_response_id` resolves prior turns owned by the key's `(app_id, principal_id)` in that app, bounded to a maximum chain depth of 64 (`<= 64`).
- **Mandatory PII/secret redaction**: Every persisted instruction, input item, tool definition, nested JSON argument/output, and response payload passes through mandatory PII and secret redaction (`ssn`, `credit_card`, `email`, `phone`, `secret_key`) before hitting PostgreSQL, independent of optional provider guardrail policies (refusing persistence cleanly when redaction would alter a key, number, identifier, or thought signature).
- **Generation fencing and self-erasure**: Disabling `apps.store_threads` increments `apps.threads_generation`, fencing prior stored chains from `previous_response_id` continuation. `GET /v1/responses/{id}` reads stored caller-owned responses while `apps.store_threads` is enabled, and `DELETE /v1/responses/{id}` stays permitted after opt-out or resource grant revocation so callers can erase their stored responses (refused if the app, user-app access, or key scope is missing).

### Prompt registry binding

Bind a stored prompt template (`POST /api/v1/admin/prompts`) to a `/v1/chat/completions` call using either the `x-kurokeep-prompt` header with a value such as `handbook-brief` or `handbook-brief@1`, or the `kurokeep` request body field.

```json
{
  "model": "<model-resource-id>",
  "kurokeep": {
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

Responses include `x-kurokeep-model` (the resource that served the completion) and `x-kurokeep-route` (when resolved via a route alias).

---

## 2. Anthropic Messages Gateway (`/v1/messages`)

Anthropic SDKs, Claude Code, and compatible clients can point their base URL at your app or management origin (`/v1/messages`) using a virtual API key with the `model.generate` scope (raise `[limits]` for long coding-agent conversations as noted below):

```bash
curl https://app.example.test/v1/messages \
  -H "x-api-key: $API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "<model-resource-id>",
    "max_tokens": 256,
    "messages": [{"role": "user", "content": "Summarize our quarterly policy."}]
  }'
```

Key protocol and security guarantees:

- **Authentication and routing surface**: Accepts `x-api-key: kkp_...` or `Authorization: Bearer kkp_...` on `/v1/messages` and `/v1/messages/*`. Sending conflicting `x-api-key` and `Authorization: Bearer` tokens, or duplicate conflicting headers, fails closed with `401`. Optional `anthropic-version` accepts supported versions (`2023-06-01`, failing closed with `400` otherwise).
- **Wire errors**: Refusals (including gateway `413` body-size and `408` timeout rejections) use Anthropic's JSON error envelope (`{"type": "error", "error": {"type": "...", "message": "..."}}`), mapping authentication, permission, not-found, rate-limit, validation, overloaded, and upstream errors cleanly.
- **Capabilities and accounting**: Translates across OpenAI-compatible, Anthropic, Gemini, and Bedrock adapters, supporting `system` prompts, `tools`/`tool_choice` and `tool_use`/`tool_result` turns (with `tool_result.is_error` accepted; separate upstream error flag propagation and streamed `thinking` output blocks deferred), capability-gated `thinking` options, `cache_control` prompt-cache breakpoints (at most 4, on tools, system text blocks, message content blocks, or top level for the last message; a value counts only when its `type` is `"ephemeral"`, and any other shape sets no breakpoint; sent to Anthropic as `cache_control` and to Bedrock Anthropic models as `cachePoint` blocks, ignored by other adapters; forwarded only to a model resource with a positive `cache_write_micros_per_mtok`, checked per failover target, and stripped for missing or zero rates; a breakpoint on a text or `tool_use` block lands on the end of its merged message, a marked system block ends a cached block without changing the system text, which every target receives and guardrails scan once exactly as without breakpoints, so marks never change a guardrail result; a system breakpoint that a redaction overlaps or leaves unclear is dropped and the request goes out without it, breakpoints are not part of the `Idempotency-Key` hash, so a retry that adds or drops them replays, and every breakpoint is sent with the default 5 minute ttl, including one that asks for `"1h"`, because pricing has one cache-write rate), route alias failover, input/output guardrails, JSON or Anthropic SSE streaming (`message_start` carries an estimated total `input_tokens`; final usage, in the JSON response or `message_delta`, reports the uncached part in `input_tokens` and cache tokens only in `cache_creation_input_tokens` and `cache_read_input_tokens`), `Idempotency-Key` `200 {"duplicate": true, ...}` privacy-safe replays (`409` on mismatches including `stream` toggles), and pre-dispatch microdollar reservations. Non-text image and PDF content blocks are rejected (deferred to Phase 3 Multimodal).
- **Cache-write pricing**: Saves for inline Bedrock and models with non-exempt connections reject an explicit `0` cache-write rate. Omitting the rate bills any cache writes at the input rate.
- **Using with Claude Code and agent SDKs**: Default conservative `[limits]` (`model_max_input_chars = 32000`, `model_max_output_tokens = 1024`, `model_max_items = 64`) reject large coding-agent tool definitions and `32k+` `max_tokens` requests. For Claude Code or multi-step coding agents, raise `[limits]` in server configuration (for example `model_max_input_chars = 400000`, `model_max_output_tokens = 32768`, `model_max_items = 256`, and `request_body_bytes = 4194304`).

---

## 3. Governed Streamable HTTP MCP Server (`/mcp`)

Kurokeep exposes `POST /mcp` using the Streamable HTTP transport (JSON-RPC 2.0, single JSON responses, no sessions). Preview origins always answer `404`; management and app origins require a valid bearer key (`kkp_...`). A present `Origin` header that is not the origin's public URL answers an empty `403` before the key is checked.

It serves `2025-03-26` (with the `initialize` handshake) and `2026-07-28` (per-request metadata and mirrored headers) on the same key and grants. How a request picks its version, the modern checks, and the error codes are in [MCP-PROTOCOL-VERSIONS.md](MCP-PROTOCOL-VERSIONS.md).

Tools, prompts, and resources are filtered by **both** the key's scopes and the principal/app three-way grants:

- `sql.query` exposes `sql__<resource>__<operation>` tools typed from declared parameters (`text`, `int`, `bool`, `date`). Statements execute through the read-only database role and never expose SQL definitions.
- `search.query` or `vector.search` exposes `search__<resource>` tools with corpus and document visibility filtering enforced before ranking.
- `model.generate` exposes `model__<resource>` tools with input/output guardrails and microdollar billing enabled. `structuredContent` is `{request_id, model, content, finish_reason?, usage}`. `finish_reason` is [normalized](CAPABILITIES.md#native-values): `length` or a provider `content_filter` can come with partial text and `isError: false`. It is absent when the provider reports none. A guardrail block is an `isError` result without it.

Quick handshake and tool discovery:

```bash
curl https://app.example.test/mcp \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

Prompt templates are exposed via `prompts/list` and `prompts/get` (readable by any valid app-bound API key for enabled global or app-scoped prompts), and sanitized resource metadata (`kurokeep://<kind>/<id>` and `kurokeep://corpus/<resource>/<corpus>`) via `resources/list` and `resources/read`.

### Upstream MCP tools

`mcp.call` exposes `upstream__<upstream_id>__<tool_name>` tools from registered upstream MCP servers, once an operator has synced, approved by hash, and granted each tool to the app and to the person or a group: [MCP-UPSTREAMS.md](MCP-UPSTREAMS.md).

---

## 4. Guardrails and Lockouts

Configure policies under Console -> **Operations -> Guardrails** (`POST /api/v1/admin/guardrails`):

- Linear-time rule types: `pii` (`ssn`, `credit_card`, `email`, `phone`, `secret_key` with Luhn verification), `prompt_injection`, and bounded `regex` patterns.
- Actions: `block`, `redact`, or `audit` on `input`, `output`, or `both` stages. Values that must not change (tool call ids, names, and thought signatures) are refused when a `redact` policy matches them, even if the replacement equals the match.
- **Dry runs** evaluate enabled policies for the selected stage. With an app selected, the test uses global policies and policies for that app. With no app selected, it uses policies across all apps and global policies. The test skips lockout checks and writes no hit records.
- Rolling `hit_limit` lockouts block calls with `guardrail_locked`. Disabling a policy stops it from evaluating new calls and leaves its locks active until they expire or are cleared. Deleting a policy removes its locks and hit history. Clearing one lock leaves other active locks in effect and keeps its hit history. Another hit can trigger a new lock while earlier hits are still inside the rolling window.
- Hit logs (`GET /api/v1/admin/guardrails/hits`) record only policy/stage/action counts and never store prompt or completion text.
- The compiled policy cache checks the PostgreSQL generation before reuse. Policy writes,
  including direct SQL, advance the generation in the same transaction. A failed generation
  check or an unreadable policy in scope refuses the request.

---

## 5. Observability and Prometheus Metrics

- **Console & API Breakdown**: `GET /api/v1/admin/usage/breakdown?days=30` aggregates requests, error counts, `p50_ms` and `p95_ms` latency percentiles, settled tokens, UTC daily rollups, and USD microdollars by resource/operation, by virtual API key (`key_prefix`), and by guardrail policy.
- **Audited CSV Export**: `POST /api/v1/admin/requests/export` and `POST /api/v1/admin/audit/export` download bounded (up to 5,000 rows), formula-injection-neutralized RFC 4180 metadata CSVs with CSRF protection and audit logging.
- **Prometheus Scrape Endpoint**: `GET /api/v1/admin/metrics` (operator session) exports `text/plain; version=0.0.4` series across two distinct classes:
  - **Monotonic process counters** (`# TYPE ... counter`, tracked in-memory per server instance from process start so database retention pruning never drops counters; capped at 4,096 distinct label tuples per family with overflow collapsed into `"_other"`):
    - `kurokeep_requests_total{app_id,resource_id,operation,outcome}`
    - `kurokeep_tokens_total{app_id,resource_id,direction}` (`input` / `output`)
    - `kurokeep_cost_micros_total{app_id,resource_id}`
    - `kurokeep_guardrail_events_total{policy_id,stage,action}`
    - `kurokeep_telemetry_dropped_total` (OTLP spans or metric batches dropped when the queue is full or export fails)
  - **Retained-window PostgreSQL and state gauges** (`# TYPE ... gauge`):
    - Retained-window aggregates: `kurokeep_retained_requests`, `kurokeep_retained_tokens`, `kurokeep_retained_cost_micros`, `kurokeep_retained_guardrail_events`, `kurokeep_request_duration_ms_sum`, and `kurokeep_request_duration_ms_count`
    - Monthly budget utilization and active counts: `kurokeep_budget_utilization_ratio{app_id,metric}` (`tokens` / `cost`), `kurokeep_active_api_keys`, `kurokeep_enabled_routes`, `kurokeep_enabled_prompts`, and `kurokeep_stored_threads`
- **OpenTelemetry GenAI (`gen_ai.*`) Export**: Configure `[telemetry]` to emit OTLP/HTTP JSON traces (`/v1/traces`) and metrics (`/v1/metrics`) without adding external collector lock-in:
  - Extracts inbound W3C `traceparent`/`tracestate` headers (or starts a head-sampled trace using `sample_ratio`). `respect_parent_sampling` defaults to `false` so untrusted callers cannot force span export; set `respect_parent_sampling = true` under `[telemetry]` when upstream traces should control sampling. Echoes `traceparent` on responses alongside `x-mw-request-id`, and forwards child `traceparent` headers to outbound HTTP model adapters.
  - Emits an HTTP `SERVER` request span per sampled request as the gateway parent span, with nested `CLIENT`/internal GenAI spans across `chat`, `embeddings`, `decide`, `thread.turn` -> `chat`, `execute_tool` -> inner `sql.query` / `search.query` / `vector.search` / `chat`, and `vector.search` -> `embeddings`.
  - Exports cumulative OTel GenAI histograms (`gen_ai.client.token.usage`, `gen_ai.client.operation.duration`, `gen_ai.server.time_to_first_token`) and `kurokeep.cost.micros` while excluding raw prompts, completions, search queries, and SQL parameter values.

---

## 6. Registry Pull-to-Deploy Hosting

To try everything locally with deterministic fixture providers and zero external spend:

```bash
docker compose -f deploy/compose.quickstart.yaml up -d --build
```

For production hosts polling an OCI registry (GHCR or Quay) by signed digest, configure `deploy/host/pull-update.sh` with `deploy/host/kurokeep-update.timer` and verify image digests and rollback paths as documented in [OPERATIONS.md](OPERATIONS.md).
