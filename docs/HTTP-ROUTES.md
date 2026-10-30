# Middleware HTTP routes

Routes, request bodies and response shapes. Contracts they rely on are in
[ARCHITECTURE.md](ARCHITECTURE.md).

Each crate exposes `pub async fn init(kernel: Kernel) -> Result<axum::Router<Kernel>, String>`
(its own state attached with `with_state`), plus `pub async fn prune(kernel: &Kernel)` for retention.
`releases` alone installs the router fallback that serves console files, app releases and previews.
JSON bodies only, except release upload. Paged lists take `limit` (default 50, clamped to 1-200)
and an opaque `cursor`, and answer `{items, <next>}` where `<next>` is null on the last page. The
name of the next-page key differs by crate: `access` (apps, principals, grants, audit) and
`releases` (release list) use `next_cursor`; `resources` (resources, connections, requests,
operations) uses `cursor`. Not paged: `GET /admin/resources/{id}/schema` (bounded, see SQL.md), `GET /admin/usage` (one row per app, at most 200 apps),
`GET /admin/corpus-grants` (at most 1000 rows, no cursor), and `GET /admin/resources/{id}/corpora`
(every corpus). `GET /admin/grants` requires `type`; there is no list of every grant type at once.

Management origin, prefix `/api/v1` (all need a management session; mutations need CSRF):

| Route | Who | Purpose |
| --- | --- | --- |
| `GET /me` | any | Principal, `is_operator`, publisher apps, `csrf_token` |
| `GET, POST /admin/apps`; `PATCH /admin/apps/{app}` | operator | App registry, enablement, header policy |
| `GET /admin/apps/{app}/releases` | operator or app publisher | `{active_release, release_version, items, next_cursor}`, newest upload first. Items: `{upload_id, release, state, active, reason, file_count, unpacked_bytes, uploaded_by, created_at, validated_at, retired_at}` (times in Unix seconds; `release` is null only for a rejected archive whose manifest named no valid id) |
| `POST /admin/apps/{app}/releases` (tar or gzip body) | operator or app publisher | Stage and validate. `201 {app, release, state: "validated", file_count, unpacked_bytes, archive_sha256}`; a rejected archive is an error (`422 validation_failed`, or `409 conflict` when the release id is already used) and is recorded as a `rejected` row |
| `POST /admin/apps/{app}/activate` `{release, expected_version}` | operator or publisher | Activate or roll back: `{app, active_release, release_version}`; a stale version is `409 conflict` |
| `POST /admin/apps/{app}/releases/{release}/retire` | operator or publisher | Retire a validated, non-active release: `{app, release, state: "retired"}` |
| `GET, POST /admin/resources`; `PATCH /admin/resources/{id}` `{enabled?, display_name?}` | operator | Resource registry. Create `{id, kind, display_name, config, enabled?}` answers `{id, kind, current_revision: 1, config}` (config redacted); an existing id is `409` |
| `POST /admin/resources/{id}/revisions` `{config, expected_revision?}` | operator | New config revision: `{id, current_revision, capabilities, config}`; a stale `expected_revision` is `409` |
| `GET, POST /admin/connections`; `PATCH /admin/connections/{id}` | operator | Model provider connections. Items and answers are the connection with its secret shown only as `{ref, set}`; an existing id is `409`, an unknown one `404`. Fields, presets and rules: [CONNECTIONS.md](CONNECTIONS.md) |
| `GET /admin/resources/{id}/schema` | operator | SQL resources: `{engine, schema, tables: [{name, kind, columns: [{name, type, nullable}]}], truncated, warnings}` for the current revision; bounded and read through the resource login ([SQL.md](SQL.md)) |
| `POST /admin/resources/{id}/dry-run` `{operation, params?, config?}` | operator | Run one named operation from the current revision, or from a proposed SQL `config` (validated, never saved or cached), at most 20 rows: `{operation, engine, revision, columns, rows, truncated, elapsed_ms}` (`revision` null for a proposed config). Audited as `resource.dry_run` with parameter names only ([SQL.md](SQL.md)) |
| `GET /admin/resources/{id}/corpora` | operator | `{items: [{id, title, embedding_resource, embedding_model, model_version, dimension, documents, chunks}]}` |
| `GET /admin/corpus-grants?resource=`; `POST, DELETE` `{type, resource, corpus, app?, principal?, document?}` | operator | `type` `app` needs `app`; `user` needs `principal`; `document` needs `principal` and `document`. List items carry the same fields plus `granted_at`; changes answer `{type, app, principal, document, changed}` |
| `GET /admin/principals`; `PATCH /admin/principals/{id}` `{is_operator}` | operator | Items `{id, issuer, subject, display_name, is_operator, last_login_at}`; the last operator cannot be removed |
| `GET /admin/grants?type=&principal_id=&app_id=&resource_id=`; `POST, DELETE` `{type, principal_id?, app_id?, resource_id?, operation?}` | operator | `type`: `user_app` and `publisher` take `principal_id, app_id`; `app_resource` takes `app_id, resource_id, operation`; `user_resource` takes `principal_id, resource_id, operation`. Create answers `201 {created: true}` or `200 {created: false}`; delete answers `204` or `404` |
| `GET /admin/requests?app=` | operator | Items `{id, app_id, release, principal_id, resource_id, resource_revision, operation, outcome, started_at, duration_ms, billing_state}`, newest first |
| `GET /admin/usage?app=` | operator | `{items}`, one usage summary per app |
| `GET /admin/budgets/{app}`; `PUT` `{token_limit, cost_limit_micros?, max_concurrent}` | operator | Allowances (`max_concurrent` at least 1). PUT answers `{app_id, budget: {token_limit, cost_limit_micros, max_concurrent}}` |
| `GET /admin/operations?state=` (default `unresolved`) | operator | Paid operations in that state, newest first |
| `POST /admin/operations/{id}/reconcile` `{to, reason, input_tokens?, output_tokens?, cost_micros?}` | operator | `to` is `settled` (with both token counts) or `released_no_charge` (with none); `reason` is 1-500 characters. Answers `{request_id, state}`; a row that is not `unresolved` is `409` |
| `GET /admin/audit?action=&target_kind=&target_id=&actor=&outcome=` | operator | Items `{id, at, actor, action, target_kind, target_id, outcome, request_id, detail}`, newest first; `outcome` is `success` or `refused` |
| `POST /admin/previews` `{app, release}` | operator | `{url, expires_in}`: a one-time URL on the preview origin, valid for `expires_in` seconds |
| `GET /auth/login`, `GET /auth/callback`, `POST /auth/logout` (no `/api/v1` prefix) | any | OIDC |

App origin, prefix `/_mw/api/v1` (app session bound to this app; mutations need CSRF):

| Route | Purpose |
| --- | --- |
| `GET /app` | `{app: {id, display_name, active_release}, release, principal: {id, display_name}, csrf_token, resources}`. Each resource lists the operations all three grants allow; SQL resources add `sql_operations` (`name`, `description`, typed `params`; never the statement), vector resources add `corpora` (`id`, `name`) granted to both app and user, and decision models add `decide_output`, the output kind: `{kind: label, labels}`, `{kind: score}` or `{kind: json}` (never the operator's schema or descriptions) |
| `POST /sql/{resource}/{operation}` `{params}` | Named SQL read on the resource's engine: `{columns: [name], rows: [[value]], truncated, request_id}`. Value mapping per engine: [SQL.md](SQL.md) |
| `POST /vector/{resource}/search` (`Idempotency-Key`) `{corpus, query, k, filters}` | Corpus search: `{corpus, matches: [{document_id, title, source_ref, chunk, text, score}], usage, request_id}` |
| `POST /models/{resource}/generate` (SSE, `Idempotency-Key`) `{system?, messages: [{role, content}], max_tokens}` | Streamed generation. `role` is `user` or `assistant`; the system prompt goes in `system`. Events: `start`, `delta`, `usage` (`{input_tokens, output_tokens, cost_micros, state}`), then `done` or `error` |
| `POST /models/{resource}/embed` (`Idempotency-Key`) `{inputs, purpose?}` | Embeddings: `{request_id, model, embeddings, usage}`. `purpose` is `document` (default) or `query`; Cohere and Gemini embed the two differently ([ADAPTERS.md](ADAPTERS.md)) |
| `POST /models/{resource}/decide` (`Idempotency-Key`) `{input, context?}` | One typed decision (`model.decide`): `{request_id, result, usage}`. `result` is a label (string), a score (number in [0, 1]) or JSON matching the resource's schema. An answer outside the contract is still charged and answers `422 decision_invalid` without the model's text; a provider failure is `502 upstream_failed`. Contract and billing: [DECISIONS.md](DECISIONS.md) |
| `GET /requests/{id}`; `GET /usage` | Caller's own request status and the app's period usage |

Also on app origins: `/_mw/auth/login|callback|logout`, and `/_mw/operator`, which redirects to the
management origin. Public apps never need a session to read files.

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
