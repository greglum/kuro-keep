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
| `crates/fixtures` | Binary: protocol-faithful local OIDC issuer, deterministic model provider, and OpenAI-compatible provider (dev/test only) |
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

Operations: `sql.query`, `search.query`, `vector.search`, `model.generate`, `model.embed`, `model.decide`
(a typed decision on a model resource's generation endpoint; [DECISIONS.md](DECISIONS.md)).
Migrations live in `migrations/` and are embedded at compile time; `crates/kernel/build.rs`
rebuilds the kernel when a migration file changes.

## Errors

JSON body `{"error": {"code": "...", "message": "...", "request_id": "...", "field": "...",
"fix": "..."}}`, `field` and `fix` optional ([HTTP-ROUTES.md](HTTP-ROUTES.md)). Stable codes:
`unauthenticated` 401, `forbidden` 403, `app_context_mismatch` 403, `csrf_failed` 403,
`not_found` 404, `unknown_origin` 421, `validation_failed` 422, `unsupported_capability` 422,
`unsupported_option` 422 (an option outside the resource's capability matrix),
`decision_invalid` 422 (a decision's answer failed its contract), `conflict` 409,
`idempotency_conflict` 409, `key_expired` 422, `allowance_exhausted` 429,
`overloaded` 503, `storage_pressure` 503, `egress_budget_exhausted` 503, `upstream_failed` 502,
`unavailable` 503, `internal` 500. Messages never include SQL, provider bodies, secrets or traces.
A malformed JSON body, query string or path parameter is `validation_failed`.

## Releases

Upload: `POST /api/v1/admin/apps/{app}/releases` on the management origin, body a `.tar` or
`.tar.gz` with `manifest.json` at the root. Limits come from config (defaults: 1 GiB compressed,
3 GiB unpacked, 25 000 files, path length 512). Rejected: absolute paths, `..`, symlinks/hard
links/devices, duplicate paths after normalization, case-only collisions, missing or extra files,
digest or size mismatch, a `release` id already used for the app. `manifest.json` may be at most
8 MiB (the portfolio's is about 62 KiB) and list no more files than the file limit; each list is
capped while it is parsed, so an oversized one is refused before it is built: `routing.redirects`,
`routing.rewrites` (also 2 000 together) and `stable_paths` at 2 000 entries, `cache` and
`cross_origin_resource` at 256. A body is received without any lock, after a best-effort check
that free disk covers `min_free_disk_bytes` plus `upload_compressed_bytes`. It must arrive within
`upload_compressed_bytes` / 1 MiB/s (about 17 minutes for 1 GiB, never under the request
timeout), and no read may stall past the request timeout. Extraction and placement then run one
at a time per deployment under a lock on the staging directory, shared with the `release-stage`
CLI, after an exact check that free disk covers `min_free_disk_bytes` plus
`upload_unpacked_bytes` (else `503 storage_pressure`). A second upload reaching that step
meanwhile is refused with `503 overloaded`; the CLI tries 5 times before failing. That step and
its cleanup finish even if the client disconnects, and a server restart waits for the lock
before clearing staging. Stored rejection reasons are cut to 512 characters.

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

Upload states: `staged -> validated -> retired` or `staged -> rejected`. Live is not a state: the
active release is `apps.active_release`, and it stays `validated` (the release list marks it with
`active: true`). Only a validated, non-active release can be retired. Files are extracted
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
are app configuration set by the operator, not manifest content. Every app-origin response,
`/_mw/*` and refusals included, gets a baseline where the operator's policy sets none:
`X-Content-Type-Options: nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`, and CSP
`frame-ancestors 'none'` (left out when the operator sets a CSP or `X-Frame-Options`). Nothing
frames an app origin; the console frames only the preview origin. Apps with `asset_visibility =
"protected"` require an app session with user-app access for every file, including `/_r/`.

Public egress guard: anonymous static bytes served per calendar month are counted and persisted;
past `public_egress_budget_bytes` the app origin answers `503 egress_budget_exhausted`, so a flood
cannot exceed the transfer budget.

## Resources and accounting

Resource configuration is versioned (`resource_revisions`); a request records the revision it used.
Credentials are references (`env:NAME` or `file:/run/secrets/name`) resolved at client creation;
values never enter the DB, API responses, logs or audit. A `file:` reference must name a regular
file of at most 16 KiB (symlinks are followed, as secret mounts use them); devices, FIFOs and
directories are refused without being read. Disabling a resource blocks new admission
and drops its pool/client; in-flight work keeps its deadline.

SQL: operator-defined named operations with typed parameters (`text`, `int`, `bool`, `date`) bound
as parameters, on one of three engines (`engine`: `postgres`, the default, `mysql` for MySQL and
MariaDB, or `sqlserver`). Each runs under its own read-only guard and time limit (PostgreSQL and
MySQL: a `READ ONLY` transaction; SQL Server: an always-rolled-back transaction, a read-only
statement check at save, and a client-enforced deadline), under a resource login that can only
read approved views. Rows and bytes are capped; exceeding a cap truncates with `truncated: true`.
Database hosts on link-local or metadata addresses are refused. Operators browse a resource's
schema and dry-run operations from the console. Engines, guards, value mapping and the operator
routes: `SQL.md`.

Vector: corpora belong to a vector resource and record `embedding_model`, `model_version`,
`dimension`. The vectors live in pgvector (the resource's own schema, loaded offline) or in a
vector store reached through a search connection (Qdrant, OpenSearch, Elasticsearch, Chroma,
Weaviate, Milvus, Pinecone, Redis),
whose corpora the resource maps onto collections or indexes. `search.query` searches either
([SEARCH.md](SEARCH.md)); the original pgvector route keeps `vector.search`. Search needs the
operation's grants plus app and user corpus grants
(`/admin/corpus-grants`); restricted documents also need a user document grant. Search embeds
the query as an accounted `model.embed` on the corpus's embedding resource, which needs the app and
user `model.embed` grants there, or rejects a mismatched model, version or dimension with
`unsupported_capability` before anything is reserved. Visibility filters run in the SQL `WHERE`
before ranking on pgvector, and inside the store's query filter on a store. Search takes an
`Idempotency-Key` because its embedding is paid.

Models: `generate` (SSE) and `embed`. Provider SDK retries are disabled. SSE events: `start`
(`request_id`, `model`, `release`, `resource_revision`), `delta` (`text`), `usage`
(`input_tokens`, `output_tokens`, `cost_micros`, `state`), then exactly one `done` or `error`
(`code`); a client that stopped reading (`slow_client`) gets neither, and the stream closes. `model_timeout_secs` must be below `request_timeout_secs`: embed and search wait for the
provider inside the request timeout, while a generate stream is bounded by the model deadline.

Connections: a model resource either names a connection (`/api/v1/admin/connections`, which
holds the protocol, endpoint, region, credential reference and network policy) or keeps inline
`provider` fields (the inline `http_fixture` test provider only with `dev_fixture_providers`).
Routes and presets are in `CONNECTIONS.md`, protocol adapters in `ADAPTERS.md`, and the egress
policy (connections and SQL databases) in `EGRESS.md`.

Paid operation lifecycle (all in PostgreSQL, one owner task per request):
`reserved -> dispatched -> settled | released_no_charge | unresolved`. Reservation is a
transaction that locks the app's budget-period row, sums reserved + dispatched + unresolved +
settled for the period, and inserts only if the estimate fits. When
`limits.model_monthly_cost_micros` is set, the same transaction also takes one deployment-wide
lock and refuses a call whose cost hold would take every app's cost obligations for the month
past it (`allowance_exhausted`); it is off by default.

The estimate is the output cap plus an estimate of the input shaped like a BPE pre-tokenizer:
each run of ASCII letters at four bytes a token, each run of digits at three, spaces after the
first in a run at four (a single space between words is free), and every other ASCII byte and
every UTF-8 byte of non-ASCII text at one token each. Chat requests add 4 tokens per message and
3 for the reply (OpenAI cookbook, "How to count tokens with tiktoken", section 6). Decide counts
the request as sent: the wrapped user message, the system instruction and the response schema.

The estimate is not a bound. Byte-level BPE never yields more tokens than the text has bytes
([tiktoken](https://github.com/openai/tiktoken), "What is BPE anyway?"), so the one-token
classes are bounds, but a letter run can split finer than four letters a token. Adversarial
ASCII input can bill about 4 times the input estimate, and at most 5 times by the byte bound
(four letters and a free space are estimated as one token). Non-ASCII input is never
undercounted. What an app pays is the settled, provider-reported usage, so the gap matters in
only two places:

- A call that ends `unresolved` holds the most it can still be billed, replacing the estimate.
  With no reported usage (deadline, provider error, shutdown, a provider that sends none) that
  is the request's byte bound: input UTF-8 bytes plus the same overheads, plus the output cap.
  After partial usage, which may not be final, each component keeps the larger of the
  reported value and its request bound. A smaller partial report never lowers either bound. Rows marked `unresolved` by startup recovery, or by shutdown after their owner task
  stopped, keep the estimate.
- Between reservation and settlement, up to `max_concurrent` open calls can each settle above
  their hold.

Known limits, by design for now:

- Settled usage is never capped at the hold. Calls admitted near the end of an allowance can
  together take the period past `token_limit` or `cost_limit_micros` by up to `max_concurrent`
  times the difference between a call's settled usage and its hold (at most four fifths of
  `model_max_input_chars` input tokens each, by the byte bound). The next reservation sees the
  overrun and refuses. The deployment ceiling has the same overrun, bounded by
  `model_max_concurrency` calls in flight.
- Allowances are per app, not per user. One user of an app can use the whole allowance, and
  unresolved holds count until an operator reconciles them, so one user's unresolved calls can
  block every user of that app for the period.

When a generate client disconnects or stops reading, the owner stops sending but keeps reading
the provider until it ends or the model deadline passes, and settles with the provider's
end-of-stream usage; the request outcome still records `client_disconnect` or `slow_client`.
The `Idempotency-Key` header is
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
  Rejected upload rows go after `retention_days`. They normally leave no files; a placement that
  failed after the rename leaves `artifacts/<app>/<release>/` for an operator to remove. The files of a release
  retired more than `retention_days` ago are removed from `artifacts/<app>/` (a retired release
  never serves or activates again); the row stays for the release list. Active, validated and
  staged releases keep their files.
- Sign-in cost: an origin serves `/auth/*` or `/_mw/auth/*` only when login is enabled
  (`login`, default on for the management origin, off for app origins; preview never), else
  404. At most 200 unexpired login flows per host, so a flood on one host cannot refuse sign-in
  on the console.
- Instance credentials: no container can reach the instance metadata service (hop limit 1 and a
  host forward-drop rule); host scripts use the instance role. A model resource that calls
  Bedrock needs a deliberate host-side credential path first.
- Admission refuses new paid work when free disk is below `min_free_disk_bytes`, and an upload
  unless free disk covers that plus `upload_compressed_bytes` (before receiving) and plus
  `upload_unpacked_bytes` (before extracting).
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

The route table and request and response shapes are in [HTTP-ROUTES.md](HTTP-ROUTES.md).
