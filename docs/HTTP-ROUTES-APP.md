# KuroGate app, gateway, and preview HTTP routes

App-origin routes (`/_mw/api/v1`), health probes (`/healthz`, `/readyz`), OpenAI-compatible gateway (`/v1/*`, `/mcp`), and preview-origin routes (`/_preview/{token}`). Shared timeouts, body limits, pagination, error shapes, and Management-origin routes (`/api/v1`) are in [HTTP-ROUTES.md](HTTP-ROUTES.md).

App origin, prefix `/_mw/api/v1` (app session bound to this app; mutations need CSRF):

| Route | Purpose |
| --- | --- |
| `GET /app` | `{app: {id, display_name, active_release}, release, principal: {id, display_name}, csrf_token, resources}`. Each resource lists the operations all three grants allow; SQL resources add `sql_operations` (`name`, `description`, typed `params`; never the statement), vector resources add `corpora` (`id`, `name`, `filters`) granted to both app and user and, with `search.query`, a `capabilities` entry for it ([SEARCH.md](SEARCH.md)), decision models add `decide_output`, the output kind: `{kind: label, labels}`, `{kind: score}` or `{kind: json}` (never the operator's schema or descriptions), and model resources add `capabilities`, the matrix of the granted operations ([CAPABILITIES.md](CAPABILITIES.md)). A SQL or model resource whose stored revision fails a save rule, or whose connection cannot be read, is left out of the list (logged); calls to it still fail closed |
| `GET /openapi.json` | The app surface's OpenAPI document |
| `POST /sql/{resource}/{operation}` `{params}` | Named SQL read on the resource's engine: `{columns: [name], rows: [[value]], truncated, request_id}`. Value mapping per engine: [SQL.md](SQL.md) |
| `POST /search/{resource}/query` (`Idempotency-Key`) `{corpus, query, k, filter?}` | `search.query` on any store: `{request_id, corpus, results: [{text, source: {document_id, title, uri, chunk}, score, metadata}], trace: {tier, adapter, score_order, visibility, k_requested, k_returned}, usage}`. Typed filters; contract: [SEARCH.md](SEARCH.md) |
| `POST /vector/{resource}/search` (`Idempotency-Key`) `{corpus, query, k, filters}` | The original pgvector search (`vector.search` grants): `{corpus, matches: [{document_id, title, source_ref, chunk, text, score}], usage, request_id}`. A store resource answers `422 unsupported_capability` |
| `POST /models/{resource}/generate` (SSE, `Idempotency-Key`) `{system?, messages: [{role, content}], max_tokens, provider_options?}` | Streamed generation. `role` is `user` or `assistant`; the system prompt goes in `system`; `provider_options` only as the resource's matrix allows. Events: `start`, `delta`, `usage` (`{input_tokens, output_tokens, cost_micros, state, native?}`), then `done` (`{finish_reason?, native?}`) or `error` |
| `POST /models/{resource}/embed` (`Idempotency-Key`) `{inputs, purpose?, dimensions?}` | Embeddings: `{request_id, model, embeddings, usage}` (`usage.native` where the provider reports counts). `dimensions`, if sent, must equal the resource's. `purpose` is `document` (default) or `query`; Cohere and Gemini embed the two differently ([ADAPTERS.md](ADAPTERS.md)) |
| `POST /models/{resource}/decide` (`Idempotency-Key`) `{input, context?}` | One typed decision (`model.decide`): `{request_id, result, finish_reason?, usage}` (`usage.native` as for generate). `result` is a label (string), a score (number in [0, 1]) or JSON matching the resource's schema. An answer outside the contract is still charged and answers `422 decision_invalid` without the model's text; a provider failure is `502 upstream_failed`. Contract and billing: [DECISIONS.md](DECISIONS.md) |
| `GET /prompts` | Enabled prompts scoped globally or to this app, with variables and default model/tokens |
| `POST /prompts/{id}/render` `{version?, variables?}` | Render a stored prompt revision for this app into `{prompt_id, version, system, user, default_model, default_max_tokens}` |
| `GET, POST, DELETE /threads`; `GET, PATCH, DELETE /threads/{id}`; `POST /threads/{id}/turns` | Opt-in per-app persistent conversation threads (`apps.store_threads`, default false), mandatory PII/secret storage redaction, branching turns over SSE (`Idempotency-Key`), and self-erasure even after opt-out or grant loss |
| `GET /requests/{id}`; `GET /usage` | Caller's own request status and the app's period usage |

Also on app origins: `/_mw/auth/login|callback|logout` (logout answers as on the management
origin). Public apps never need a session to read files. Every origin answers `GET /healthz`
(process up) and `GET /readyz` (database reachable, migrations current, artifact directory
present), with no auth and no detail. Global admission reserves one additional in-flight permit for
credential-free `GET /healthz` probes (no query string, `Cookie`, or `Authorization` header),
allowing one probe at a time to succeed while ordinary request capacity is saturated (additional
concurrent probes receive `503 overloaded`), whereas `/readyz` stays on ordinary admission so a
saturated instance can fail readiness and stop receiving traffic.

OpenAI-compatible gateway on management and app origins, prefix `/v1` (`Authorization: Bearer kgk_...`,
never browser cookies; `404` on preview origins; errors use OpenAI JSON format):

| Route | Scope | Purpose |
| --- | --- | --- |
| `GET /v1/models` | `model.generate` or `model.embed` | List enabled model resources and `model.generate` routing aliases granted to the key's principal and app |
| `GET /v1/models/{model}` | `model.generate` or `model.embed` | Retrieve one enabled model resource or `model.generate` routing alias visible under the key's scopes, effective grants, and current revision capabilities; returns a uniform OpenAI `404` on unknown, invalid, out-of-scope, or ungranted IDs |
| `POST /v1/chat/completions` | `model.generate` | OpenAI chat completions (`stream: false` JSON or `stream: true` SSE with `stream_options.include_usage`), route alias resolution (`x-kurogate-route` / `x-kurogate-model`), automatic failover on retryable saturation or pre-delta upstream failure, guardrails, and prompt rendering |
| `POST /v1/embeddings` | `model.embed` | OpenAI embeddings (`input` string or array, `encoding_format` `"float"` or `"base64"`, optional `dimensions`), input guardrails, attributed to the API key |
| `POST /mcp` | key scopes + grants | Governed Streamable HTTP MCP server (`mcp-protocol-version: 2025-03-26`, JSON-RPC 2.0: `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call` for `sql__*`, `search__*`, and `model__*`, `prompts/list`, `prompts/get`, `resources/list`, and `resources/read`) |

Each `POST /api/v1/admin/previews` mints a one-time URL on a distinct subdomain of the configured
preview host, such as `https://pv-<32 lowercase hex digits>.preview.example.test`. The token lasts
60 seconds and is bound to the operator principal, app, release, and minted host. A browser
navigation to `GET /_preview/{token}` on that host exchanges the token for a 30-minute preview
session and redirects to `/`. The redirect sends `Clear-Site-Data: "storage", "cache"`.

A top-level navigation gets a host-only `HttpOnly` cookie with `SameSite=Lax`. An iframe navigation
gets a separate host-only `HttpOnly` cookie with `SameSite=None; Secure; Partitioned`. The server
rejects requests carrying more than one preview cookie. Session access stays bound to the minted
host, navigation mode, and release. Cookie-authenticated subresource requests must come from the
same origin. Cookieless requests may read eligible release-pinned `/_r/` assets on a public app's
active preview host, with public egress metering.

Both modes use `sandbox allow-scripts allow-same-origin`. Each mint has its own browser origin and
storage, even for repeated previews of the same release. The preview has no API routes and refuses
service-worker scripts. Its content security policy blocks script connections, form submissions,
and popups. The management origin is the only allowed frame ancestor, and a framed preview cannot
navigate the management window.
