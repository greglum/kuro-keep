# Middleware architecture and contracts

This subtree is self-contained: `scripts/export.sh` copies it into an empty directory that
builds and runs without the parent repository. Nothing here imports portfolio source or names
a production domain. Deployment bindings (hosts, issuer, providers, prices, limits) come from
configuration.

Product contract: parent issue #829 (AC01-AC18) and children #830, #831, #832. This file is the
implementation contract every module follows. Change it in the same commit as any behavior it
describes.

## Layout and ownership

| Path | Owns |
| --- | --- |
| `crates/kernel` | Config, errors, DB pool, request context, origin resolution, JSON/query/path extractors, audit writer, the three-grant `authorize` check |
| `crates/access` | OIDC login, sessions, CSRF, operator/publisher roles, grant and app administration API, audit reads |
| `crates/releases` | Artifact staging, validation, activation, rollback, release-pinned serving, public egress guard |
| `crates/resources` | SQL, vector and model resources, admission/accounting, SSE, reconciliation, app resource API |
| `crates/server` | Binary: router assembly, startup checks, bounded shutdown, health/readiness, CLI |
| `crates/fixtures` | Binary: protocol-faithful local OIDC issuer and deterministic model provider (dev/test only) |
| `console/` | Portable operator console (Vite + Preact), also the Workbench app release |
| `migrations/` | SQLx migrations. `0001` kernel, `1xxx` access/releases, `2xxx` resources |
| `deploy/` | Dockerfiles, Compose, Caddy, Kubernetes manifests |
| `docs/` | This contract, operations and recovery runbooks |

## Origins and app context

Every request resolves an origin from the `Host` header against `[[origins]]` in config. The
TLS proxy routes only configured hosts, so `Host` is trusted; `X-Forwarded-For` and
`X-Forwarded-Proto` are honored only from `trusted_proxies` CIDRs. Unknown hosts get
`421 unknown_origin`. Request bodies, query strings and path IDs never create app context; a
path app ID must equal the resolved app or the request is `403 app_context_mismatch`.

| Origin kind | Serves | Session kind |
| --- | --- | --- |
| `management` | Console static files at `console_base_path`; `/api/v1/admin/*`; `/auth/*` | `management` |
| `app` | The app's active release; `/_mw/api/v1/*`; `/_mw/auth/*`; `/_r/<release>/*` | `app` (bound to that app) |
| `preview` | Read-only rendering of a selected release for operators | `preview` (bound to operator) |

Platform paths on app origins live under `/_mw/` and `/_r/`. They never fall through to the
app's SPA fallback: an unknown path there is a JSON `404 not_found`.

## Identity and sessions

- One OIDC issuer. Authorization code flow with PKCE (S256), `state` and `nonce`, run by the
  server. The ID token is validated (issuer, audience, expiry, nonce, signature from JWKS).
  Principals are `(issuer, subject)`; email is display data only.
- Sessions are server-side rows. The cookie holds a random 256-bit token; the row stores its
  SHA-256. Cookie: `__Host-mw_session` (`Secure; HttpOnly; Path=/; SameSite=Lax`). With
  `dev_insecure_cookies = true` (refused unless every origin is `localhost`/`127.0.0.1`/`*.localhost`)
  the name is `mw_session` without `Secure`.
- A session is bound to the origin host and kind it was created on. A cookie presented on
  another host is ignored.
- Mutations (`POST/PUT/PATCH/DELETE`) require header `x-csrf-token` equal to the session's CSRF
  token and an `Origin` header equal to the session origin.
- `return_to` must be a relative path on the same origin.
- Operator status comes only from `principals.is_operator`, set by the `bootstrap-operator`
  CLI or by an existing operator. Publishers are per app (`app_publishers`).

## Authorization

`kernel::authz::authorize(tx, principal, app, resource, operation)` checks, in one read:
current user-app access, app-resource-operation grant, user-resource-operation grant, resource
enabled, app enabled. It returns a `GrantSnapshot` (ids and current config revision) recorded on
the request. Declared dependencies grant nothing. Revocation deletes the grant row; the next call
fails. Rollback of a release never touches grants.

Operations: `sql.query`, `vector.search`, `model.generate`, `model.embed`.

## Errors

JSON body `{"error": {"code": "...", "message": "...", "request_id": "..."}}`. Stable codes:
`unauthenticated` 401, `forbidden` 403, `app_context_mismatch` 403, `csrf_failed` 403,
`not_found` 404, `unknown_origin` 421, `validation_failed` 422, `unsupported_capability` 422,
`conflict` 409, `idempotency_conflict` 409, `key_expired` 422, `allowance_exhausted` 429,
`overloaded` 503, `storage_pressure` 503, `egress_budget_exhausted` 503, `upstream_failed` 502,
`unavailable` 503, `internal` 500. Messages never include SQL, provider bodies, secrets or traces.
A malformed JSON body, query string or path parameter is `validation_failed`.

## Releases

Upload: `POST /api/v1/admin/apps/{app}/releases` on the management origin, body a `.tar` or
`.tar.gz` with `manifest.json` at the root. Limits come from config (defaults: 1 GiB compressed,
3 GiB unpacked, 25 000 files, path length 512). Rejected: absolute paths, `..`, symlinks/hard
links/devices, duplicate paths after normalization, case-only collisions, missing or extra files,
digest or size mismatch, a `release` id already used for the app.

```json
{
  "schema": 1,
  "app": "portfolio",
  "release": "5.0.0-1a2b3c4",
  "base": "/_r/5.0.0-1a2b3c4/",
  "entry": "index.html",
  "files": { "index.html": { "sha256": "<hex>", "size": 2210 } },
  "routing": {
    "redirects": [{ "from": "/projects", "to": "/work", "status": 301 }],
    "rewrites": [{ "from": "/work", "to": "pages/work.html" },
                 { "from": "/learn/skills/<name>", "to": "pages/learn/skills/<name>.html" }],
    "trailing_slash": "redirect_strip",
    "spa_fallback": "index.html"
  },
  "stable_paths": ["robots.txt", "images/", "media/"],
  "cache": [{ "prefix": "assets/", "cache_control": "public, max-age=31536000, immutable" }],
  "cross_origin_resource": ["artifact-preview.css"]
}
```

States: `staged -> validated -> (active | retired)` or `staged -> rejected`. Files are extracted
into a staging directory, verified, then renamed into `artifacts/<app>/<release>/` and made
read-only. Activation is `UPDATE apps SET active_release = $new, release_version = release_version + 1
WHERE id = $app AND release_version = $expected`; a stale `expected` returns `409 conflict`.
The operator CLI (`release-stage`, `release-activate`; see Operations) calls the same staging and
activation functions as these routes, so its archives meet the same limits and checks.

Serving on an app origin, in order:
1. `/_mw/*` platform routes; `/_r/<release>/<path>` serves that release's file if the release
   exists and is not retired (`404` otherwise, never another release's bytes).
2. Manifest redirects, then trailing-slash rule.
3. Manifest rewrites and `/` to the entry.
4. `stable_paths`: exact files or prefixes resolved against the active release.
5. A path with a dot that matched nothing is `404`; an extensionless path gets `spa_fallback`.

Management-origin responses (console files, `/api/v1`, `/auth`) carry a fixed policy set by the server: CSP `default-src 'self'` with `connect-src 'self'`, `frame-src` limited to the preview origin and `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `nosniff`, `Referrer-Policy: no-referrer`, `Cross-Origin-Opener-Policy: same-origin`, a restrictive `Permissions-Policy`, and HSTS when cookies are `Secure`. Documents carry `x-mw-release: <app>@<release>` and `x-mw-request-id`. Release-scoped files are
immutable and cacheable; documents are `no-cache`. Security headers (CSP, frame policy, HSTS, etc.)
are app configuration set by the operator, not manifest content. Apps with `asset_visibility =
"protected"` require an app session with user-app access for every file, including `/_r/`.

Public egress guard: anonymous static bytes served per calendar month are counted and persisted;
past `public_egress_budget_bytes` the app origin answers `503 egress_budget_exhausted`, so a flood
cannot exceed the transfer budget.

## Resources and accounting

Resource configuration is versioned (`resource_revisions`); a request records the revision it used.
Credentials are references (`env:NAME` or `file:/run/secrets/name`) resolved at client creation;
values never enter the DB, API responses, logs or audit. Disabling a resource blocks new admission
and drops its pool/client; in-flight work keeps its deadline.

SQL: operator-defined named operations with typed parameters (`text`, `int`, `bool`, `date`) bound
as parameters, executed in a `READ ONLY` transaction with `statement_timeout`, under a resource role
that can only read approved views. Rows and bytes are capped; exceeding a cap truncates with
`truncated: true`.

Vector: corpora belong to a vector resource and record `embedding_model`, `model_version`,
`dimension`. Search needs the `vector.search` grants plus app and user corpus grants
(`/admin/corpus-grants`); restricted documents also need a user document grant. Search embeds
the query as an accounted `model.embed` on the corpus's embedding resource, which needs the app and
user `model.embed` grants there, or rejects a mismatched model, version or dimension with
`unsupported_capability` before anything is reserved. Visibility filters run in the SQL `WHERE`
before ranking. Search takes an `Idempotency-Key` because its embedding is paid.

Models: `generate` (SSE) and `embed`. Provider SDK retries are disabled. SSE events: `start`
(`request_id`, `model`, `release`, `resource_revision`), `delta` (`text`), `usage`
(`input_tokens`, `output_tokens`, `cost_micros`, `state`), then exactly one `done` or `error`
(`code`). `model_timeout_secs` must be below `request_timeout_secs`: embed and search wait for the
provider inside the request timeout, while a generate stream is bounded by the model deadline.

Paid operation lifecycle (all in PostgreSQL, one owner task per request):
`reserved -> dispatched -> settled | released_no_charge | unresolved`. Reservation is a
transaction that locks the app's budget-period row, sums reserved + dispatched + unresolved +
settled for the period, and inserts only if the estimate fits. The `Idempotency-Key` header is
`v1.<unix_seconds>.<random>`; the stored key hash covers key, app, principal, operation, input
hash and resource revision. Keys older than `idempotency_window` or more than 60 s in the future
are `key_expired`. A duplicate returns `200 {"duplicate": true, "request_id", "billing_state"}`
for the original (`409 idempotency_conflict` if the hash differs), never dispatches and never
replays output. Idempotency records are pruned only after their window plus the future skew and a
margin. Dispatch intent is committed before the provider call; a client that leaves before that
releases with no charge, and after it, only a provider's proof of no request releases without
charge. Startup and shutdown mark every `reserved` or `dispatched` row `unresolved`. The owner
task that dispatched an operation may still settle it once with provider-reported usage after it
was marked `unresolved`. Otherwise only an operator reconciliation (with a reason, audited) moves
`unresolved` to `settled` (cost derived from the recorded revision's pricing when omitted) or
`released_no_charge`.

## Operations

- `GET /healthz` (process up) and `GET /readyz` (DB reachable, migrations current, artifact dir
  writable, free disk above `min_free_disk_bytes`) on every origin, no auth, no detail.
- Shutdown: stop accepting, wait `shutdown_grace` for in-flight requests, then mark still-open paid
  operations `unresolved` before exit.
- Logs are JSON lines with request id, origin, route template, status, latency, app, release,
  principal id, resource id, operation id. Never bodies, prompts, model text, SQL rows, documents,
  cookies, tokens or credentials.
- Retention: hourly, in bounded batches. Request metadata and audit events older than
  `retention_days` are deleted (audit events by `access::prune`), except unresolved operations
  and idempotency records still inside their window. Expired sessions and login flows go too.
- Sign-in cost: an origin serves `/auth/*` or `/_mw/auth/*` only when login is enabled
  (`login`, default on for the management origin, off for app origins; preview never), else
  404. At most 200 unexpired login flows per host, so a flood on one host cannot refuse sign-in
  on the console.
- Instance credentials: no container can reach the instance metadata service (hop limit 1 and a
  host forward-drop rule); host scripts use the instance role. A model resource that calls
  Bedrock needs a deliberate host-side credential path first.
- Admission refuses new paid and upload work when free disk is below `min_free_disk_bytes`.
- Operator CLI: `middleware <command>` inside the host's middleware container. `app-ensure <app>
  <display_name> <public|protected> [--header-policy file.json]` creates or updates an app,
  `release-stage <app> <archive>` stages a local archive, `release-status <app>` reads the active
  release and `release_version`, and `release-activate <app> <release> --expected-version N`
  activates. Each calls the same function as the matching admin route (same validation,
  transaction and rejection rows), with no session and no authorization check. Trust boundary:
  only root on the host can exec into the container, and the only remote path to root is SSM Run
  Command through the `middleware-deployer` role, which is limited to this instance and the stock
  shell document and assumable only by the named admin principals. Every action is audited with
  `actor_principal` NULL and `"source": "cli"` in the detail, and staged releases record
  `uploaded_by` NULL. `deploy/publish-frontend.sh` is the non-interactive release path that uses
  it (docs/OPERATIONS.md).
- Backup: `middleware backup` writes a consistent `pg_dump` of the control database and a tar of
  artifacts referenced by it, with a manifest of digests. Restore is a separate procedure in
  `docs/RECOVERY.md`; restored `dispatched` rows become `unresolved`.

## HTTP routes

Each crate exposes `pub async fn init(kernel: Kernel) -> Result<axum::Router<Kernel>, String>`
(its own state attached with `with_state`), plus `pub async fn prune(kernel: &Kernel)` for retention.
`releases` alone installs the router fallback that serves console files, app releases and previews.
JSON bodies only, except release upload. Lists take `limit` (default 50, clamped to 1-200) and an opaque `cursor`.

Management origin, prefix `/api/v1` (all need a management session; mutations need CSRF):

| Route | Who | Purpose |
| --- | --- | --- |
| `GET /me` | any | Principal, `is_operator`, publisher apps, `csrf_token` |
| `GET, POST /admin/apps`; `PATCH /admin/apps/{app}` | operator | App registry, enablement, header policy |
| `GET /admin/apps/{app}/releases`; `POST` (tar body) | operator or app publisher | Stage and validate a release. List items: `{upload_id, release, state, active, reason, file_count, unpacked_bytes, uploaded_by, created_at, validated_at, retired_at}` (times in Unix seconds; `release` is null only for a rejected archive whose manifest named no valid id) |
| `POST /admin/apps/{app}/activate` `{release, expected_version}` | operator or publisher | Activate or roll back |
| `POST /admin/apps/{app}/releases/{release}/retire` | operator or publisher | Retire a non-active release |
| `GET, POST /admin/resources`; `PATCH /admin/resources/{id}`; `POST /admin/resources/{id}/revisions` | operator | Resource registry and versioned config |
| `GET /admin/resources/{id}/corpora` | operator | Loaded corpora and embedding metadata |
| `GET, POST, DELETE /admin/corpus-grants` (`type`: `app`, `user`, `document`) | operator | Corpus and restricted-document grants |
| `GET /admin/principals`; `PATCH /admin/principals/{id}` | operator | Known principals, operator flag |
| `GET, POST, DELETE /admin/grants` (`type`: `user_app`, `app_resource`, `user_resource`, `publisher`) | operator | Grants |
| `GET /admin/requests`, `GET /admin/usage`, `GET, PUT /admin/budgets/{app}` | operator | Request metadata, usage, allowances |
| `GET /admin/operations?state=unresolved`; `POST /admin/operations/{id}/reconcile` | operator | Reconciliation with reason |
| `GET /admin/audit` | operator | Audit events |
| `POST /admin/previews` `{app, release}` | operator | One-time preview URL on the preview origin |
| `GET /auth/login`, `GET /auth/callback`, `POST /auth/logout` (no `/api/v1` prefix) | any | OIDC |

App origin, prefix `/_mw/api/v1` (app session bound to this app; mutations need CSRF):

| Route | Purpose |
| --- | --- |
| `GET /app` | `{app: {id, display_name, active_release}, release, principal: {id, display_name}, csrf_token, resources}`. Each resource lists the operations all three grants allow; SQL resources add `sql_operations` (`name`, `description`, typed `params`; never the statement), vector resources add `corpora` (`id`, `name`) granted to both app and user |
| `POST /sql/{resource}/{operation}` `{params}` | Named SQL read: `{columns: [name], rows: [[value]], truncated, request_id}` |
| `POST /vector/{resource}/search` (`Idempotency-Key`) `{corpus, query, k, filters}` | Corpus search: `{corpus, matches: [{document_id, title, source_ref, chunk, text, score}], usage, request_id}` |
| `POST /models/{resource}/generate` (SSE, `Idempotency-Key`) `{messages, max_tokens}` | Streamed generation |
| `POST /models/{resource}/embed` (`Idempotency-Key`) `{inputs}` | Embeddings |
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
