# KuroGate HTTP routes

Routes, request bodies and response shapes. Contracts they rely on are in
[ARCHITECTURE.md](ARCHITECTURE.md).

Each crate's `init` returns its router and `prune` runs its retention; `releases` alone installs
the fallback that serves console files, app releases and previews.
JSON bodies only, except release upload. Every route but release upload, the fallback included,
runs under `request_timeout_secs` (`408` past it) until its response head; upload is refused
when its body stalls for `request_timeout_secs` or outlives its whole-body deadline. A response
whose writes make no progress for 60 s (a client that stopped reading) loses its connection,
which ends a streamed file or event body. The body limit (`request_body_bytes`, 1 MiB by
default) also covers the fallback, so a request to an unmatched app-origin path whose
`Content-Length` is over it gets `413`. Paged lists take `limit` (default 50, clamped to 1-200)
and an opaque `cursor`, and answer `{items, <next>}` where `<next>` is null once a page
comes back short (a full last page still carries one, and the page after it is empty). The
name of the next-page key differs by crate: `access` (apps, principals, grants, audit) and
`releases` (release list) use `next_cursor`; `resources` (resources, connections, requests,
operations, corpus grants) uses `cursor`. Not paged: `GET /admin/resources/{id}/schema` (bounded, see SQL.md), `GET /admin/usage` (one row per app, at most 200 apps),
and `GET /admin/resources/{id}/corpora` (every corpus). `GET /admin/grants` requires `type`; there is no list of every grant type at once.

Errors share one body: `{"error": {code, message, request_id, field?, fix?}}`, except the HTTP
layer's bare `408` (past `request_timeout_secs`) and `413` (a `Content-Length` over the body
limit). A body that passes the limit while streaming is a JSON `422` on routes that parse JSON
bodies, and a plain-text `413` on the call routes that read raw bytes (sql, generate, embed,
decide, search). `field` is a JSON
pointer (RFC 6901) to the request body field at fault (`/max_tokens`,
`/provider_options/anthropic/thinking/budget_tokens`, `/params/day`); it is absent for headers and
path parts, which `fix` names instead. `fix` is one fixed sentence of what to do: which grant is
missing (app or user, and the operation; a caller with no access to the app, or naming a resource
the app holds no grant on, gets plain `forbidden`), which allowance limit was reached
(`token_limit`, `cost_limit_micros`, `max_concurrent`, or no allowance), how to form or renew an
`Idempotency-Key`, an egress budget or endpoint refusal, or a `decision_invalid` retry. Neither
ever carries secrets, SQL values, provider bodies or model text. Codes are stable.
`422 unsupported_option` refuses an option outside the resource's capability matrix
([CAPABILITIES.md](CAPABILITIES.md)). The paid app routes (`/models/{resource}/generate`, `embed`
and `decide`, and both vector searches, which embed the query) answer `409 conflict` when an
operator changes the model resource's revision, or disables or edits its connection, while the
call is being admitted; nothing is reserved, and a retry runs on the new configuration. Generated OpenAPI documents: `GET /api/v1/admin/openapi.json`
(operator surface, operators) and `GET /_mw/api/v1/openapi.json` (app surface, app sessions).

Management origin, prefix `/api/v1` (all need a management session; mutations need CSRF):

| Route | Who | Purpose |
| --- | --- | --- |
| `GET /me` | any | Principal, `is_operator`, publisher apps, `csrf_token` |
| `GET, POST /admin/apps`; `PATCH /admin/apps/{app}` | operator | App registry, enablement, header policy |
| `GET /admin/apps/{app}/releases` | operator or app publisher | `{active_release, release_version, items, next_cursor}`, newest upload first. Items: `{upload_id, release, state, active, reason, file_count, unpacked_bytes, uploaded_by, created_at, validated_at, retired_at, active_since}` (times in Unix seconds; `active_since` is when the active release was last made active, rollbacks included, and null on every other item; `release` is null only for a rejected archive whose manifest named no valid id) |
| `POST /admin/apps/{app}/releases` (tar or gzip body) | operator or app publisher | Stage and validate. `201 {app, release, state: "validated", file_count, unpacked_bytes, archive_sha256}`; a rejected archive is `422 validation_failed` (or `409 conflict` for a used release id) and a `rejected` row. Disk, concurrency and time limits (`503 overloaded`, `503 storage_pressure`): [RELEASES.md](RELEASES.md) |
| `POST /admin/apps/{app}/activate` `{release, expected_version}` | operator or publisher | Activate or roll back: `{app, active_release, release_version}`; a stale version is `409 conflict` |
| `POST /admin/apps/{app}/releases/{release}/retire` | operator or publisher | Retire a validated, non-active release: `{app, release, state: "retired"}` |
| `GET, POST /admin/resources`; `PATCH /admin/resources/{id}` `{enabled?, display_name?}` | operator | Resource registry. Create `{id, kind, display_name, config, enabled?}` answers `{id, kind, current_revision: 1, config}` (config redacted); an existing id is `409` |
| `POST /admin/resources/{id}/revisions` `{config, expected_revision?}` | operator | New config revision: `{id, current_revision, capabilities, config}`; a stale `expected_revision` is `409` |
| `GET, POST /admin/connections`; `PATCH /admin/connections/{id}` | operator | Model provider connections. Items and answers are the connection with its secret shown only as `{ref, set}`; an existing id is `409`, an unknown one `404`. Fields, presets and rules: [CONNECTIONS.md](CONNECTIONS.md) |
| `GET /admin/resources/{id}/schema` | operator | SQL resources: `{engine, schema, tables: [{name, kind, columns: [{name, type, nullable}]}], truncated, warnings}` for the current revision; bounded and read through the resource login ([SQL.md](SQL.md)) |
| `POST /admin/resources/{id}/dry-run` `{operation, params?, config?}` | operator | Run one named operation from the current revision, or from a proposed SQL `config` (validated, never saved or cached), at most 20 rows: `{operation, engine, revision, columns, rows, truncated, elapsed_ms}` (`revision` null for a proposed config). Audited as `resource.dry_run` with parameter names only ([SQL.md](SQL.md)) |
| `GET /admin/resources/{id}/capabilities` | operator | Model resources: `{id, revision, capabilities, available_provider_options}`, the current revision's capability matrix per operation and the provider options its connection's preset could enable ([CAPABILITIES.md](CAPABILITIES.md)). Vector resources answer the same shape with the search matrix and an empty `available_provider_options`. Not the `capabilities` operation list on resource rows |
| `GET /admin/openapi.json` | operator | The operator surface's OpenAPI document |
| `GET /admin/resources/{id}/corpora` | operator | pgvector: `{items: [{id, title, embedding_resource, embedding_model, model_version, dimension, documents, chunks}]}`. Store and managed resources: `{items: [{id, title, embedding_resource, embedding_model, model_version, dimension, collection, filters}]}`, with no counts (the store owns its documents) |
| `GET /admin/corpus-grants?resource=`; `POST, DELETE` `{type, resource, corpus, app?, principal?, group?, document?}` | operator | `type` `app` needs `app`; `user` needs `principal`; `group` needs `group`; `document` needs `principal` and `document`. Paged in (resource, corpus, type, grantee, document) order; list items carry the same fields plus `granted_at`; changes answer `{type, app, principal, group, document, changed}` |
| `GET /admin/principals`; `PATCH /admin/principals/{id}` `{is_operator}` | operator | Items `{id, issuer, subject, display_name, is_operator, last_login_at}`; the last operator cannot be removed |
| `GET, POST /admin/groups`; `PATCH, DELETE /admin/groups/{id}`; `GET, POST /admin/groups/{id}/members`; `DELETE /admin/groups/{id}/members/{principal_id}` | operator | Named groups and manual memberships (`source = 'manual'`; optional OIDC claim sync adds/removes `source = 'oidc'` rows matching pre-created groups only) |
| `GET, POST /admin/api-keys`; `POST /admin/api-keys/{id}/revoke` | operator | Virtual API keys (`kgk_...`) bound to a principal and app (`model.generate`, `model.embed`, `sql.query`, `search.query`, `vector.search`, optional `rpm_limit`, `tpm_limit`, `monthly_budget_micros`, `expires_in_days`); create returns plaintext `token` once |
| `GET, POST /admin/guardrails`; `PATCH, DELETE /admin/guardrails/{id}` | operator | Input/output guardrail policies (`pii`, `prompt_injection`, `regex` rules with `block`/`redact`/`audit` and optional `hit_limit` lockouts) |
| `POST /admin/guardrails/evaluate` `{app_id?, stage, text}` | operator | Dry-run evaluation against enabled policies without writing hits or locks |
| `GET /admin/guardrails/hits`; `GET /admin/guardrails/locks`; `DELETE /admin/guardrails/locks/{id}` | operator | Metadata-only guardrail hit log (`app_id?`, `policy_id?`) and active lockout listing / manual clearing |
| `GET, POST /admin/prompts`; `GET, PUT, PATCH, DELETE /admin/prompts/{id}` | operator | Versioned prompt registry (`PUT` appends immutable `v+1`; `PATCH` updates metadata/enablement) |
| `POST /admin/prompts/{id}/render` `{version?, variables?}` | operator | Preview-render a stored prompt version with scalar variables and defaults |
| `GET, POST /admin/routes`; `PATCH, DELETE /admin/routes/{id}` | operator | Model routing aliases (`failover` priority list or `weighted` distribution across granted model resources) |
| `GET /admin/grants?type=&principal_id=&group_id=&app_id=&resource_id=`; `POST, DELETE` `{type, principal_id?, group_id?, app_id?, resource_id?, operation?}` | operator | `type`: `user_app` and `publisher` take `principal_id, app_id`; `group_app` takes `group_id, app_id`; `app_resource` takes `app_id, resource_id, operation`; `user_resource` takes `principal_id, resource_id, operation`; `group_resource` takes `group_id, resource_id, operation`. Create answers `201 {created: true}` or `200 {created: false}`; delete answers `204` or `404` |
| `GET /admin/requests?app=` | operator | Items `{id, app_id, release, principal_id, api_key_id, api_key_prefix, resource_id, resource_revision, operation, outcome, started_at, duration_ms, billing_state, native_finish_reason}`, newest first |
| `POST /admin/requests/export` `{app?, days?, limit?}` | operator | Audited RFC 4180 CSV download (`text/csv`, `Cache-Control: no-store`, formula-injection neutralized, `X-KuroGate-Truncated`) of request and billing metadata over `days` (1 to 90, default 30) and `limit` (1 to 5000, default 1000) |
| `GET /admin/usage?app=` | operator | `{items}`, one usage summary per app |
| `GET /admin/usage/breakdown?days=&app_id=` | operator | `{window_days, summary, by_model, by_key, by_day, guardrail_hits}` aggregated over `days` (1 to 90), including `p50_ms` and `p95_ms` latency percentiles and UTC daily rollups |
| `GET /admin/metrics` | operator | Prometheus text exposition (`text/plain; version=0.0.4`) of request, duration, token, cost, guardrail, key, route, prompt, stored thread, and budget utilization metrics |
| `GET /admin/budgets/{app}`; `PUT` `{token_limit, cost_limit_micros?, max_concurrent}` | operator | Allowances (`max_concurrent` at least 1). PUT answers `{app_id, budget: {token_limit, cost_limit_micros, max_concurrent}}` |
| `GET /admin/budgets/{app}/principals`; `PUT, DELETE /admin/budgets/{app}/principals/{principal_id}` | operator | Optional per-user monthly allowances (`{token_limit, cost_limit_micros?}`) enforced inside the app allowance |
| `GET /admin/operations?state=` (default `unresolved`) | operator | Paid operations in that state, newest first |
| `POST /admin/operations/{id}/reconcile` `{to, reason, input_tokens?, output_tokens?, cost_micros?}` | operator | `to` is `settled` (with both token counts) or `released_no_charge` (with none); `reason` is 1-500 characters. Answers `{request_id, state}`; a row that is not `unresolved` is `409` |
| `GET /admin/audit?action=&target_kind=&target_id=&actor=&outcome=` | operator | Items `{id, at, actor, action, target_kind, target_id, outcome, request_id, detail}`, newest first; `outcome` is `success` or `refused`. `target_id` needs `target_kind` (`422 validation_failed` without it) |
| `POST /admin/audit/export` `{days?, limit?, action?, target_kind?, target_id?, actor?, outcome?}` | operator | Audited RFC 4180 CSV download (`text/csv`, formula-injection neutralized, `X-KuroGate-Truncated`) of audit events over `days` (1 to 90, default 30) and `limit` (1 to 5000, default 1000) |
| `POST /admin/previews` `{app, release}` | operator | `{url, expires_in}`: a one-time URL on the preview origin, valid for `expires_in` seconds |
| `GET /auth/login`, `GET /auth/callback`, `POST /auth/logout` (no `/api/v1` prefix) | any | OIDC. Logout (CSRF) revokes the session, clears the cookie and answers `{redirect}`: the issuer's sign-out URL, or `/` when it has none. The client navigates the browser there, because only a top-level visit carries the issuer's cookies and ends its session |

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
present), with no auth and no detail.

OpenAI-compatible gateway on management and app origins, prefix `/v1` (`Authorization: Bearer kgk_...`,
never browser cookies; `404` on preview origins; errors use OpenAI JSON format):

| Route | Scope | Purpose |
| --- | --- | --- |
| `GET /v1/models` | `model.generate` or `model.embed` | List enabled model resources and `model.generate` routing aliases granted to the key's principal and app |
| `POST /v1/chat/completions` | `model.generate` | OpenAI chat completions (`stream: false` JSON or `stream: true` SSE with `stream_options.include_usage`), route alias resolution (`x-kurogate-route` / `x-kurogate-model`), automatic failover on retryable saturation or pre-delta upstream failure, guardrails, and prompt rendering |
| `POST /v1/embeddings` | `model.embed` | OpenAI embeddings (`input` string or array), attributed to the API key |
| `POST /mcp` | key scopes + grants | Governed Streamable HTTP MCP server (`mcp-protocol-version: 2025-03-26`, JSON-RPC 2.0: `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call` for `sql__*`, `search__*`, and `model__*`, `prompts/list`, `prompts/get`, `resources/list`, and `resources/read`) |

Preview origin: `GET /_preview/{token}` exchanges a one-time token (60 s, single use, bound to the
operator principal, app and release) for a preview session, then serves only that release's files.
It has no API routes and refuses service-worker scripts. Responses carry a restrictive CSP
(`connect-src 'none'`, `form-action 'none'`, `sandbox` without forms or popups and without
`allow-top-navigation`, so a framed preview cannot navigate the console; a top-level document can
still navigate itself, `frame-ancestors` set to the management origin). Framed in the console the
document is an opaque origin (`sandbox allow-scripts`); a top-level visit (`Sec-Fetch-Dest:
document`) adds `allow-same-origin`, because a top-level opaque document sends no cookie on its
own subresource requests. Top-level previews of different releases therefore share the preview
origin's storage, so the token exchange's `302` sends `Clear-Site-Data: "storage", "cache"` and
each preview starts empty. The preview cookie is `HttpOnly`, so scripts still cannot read it or
call anything.
