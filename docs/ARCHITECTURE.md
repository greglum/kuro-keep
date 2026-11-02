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
| `crates/fixtures` | Binary: protocol-faithful local OIDC issuer, deterministic model provider, OpenAI-compatible provider, other model vendor doubles (`vendors`) and vector store doubles (`stores`) (dev/test only) |
| `console/` | Portable operator console (Vite + Preact), also the Workbench app release |
| `migrations/` | SQLx migrations. `0xxx` kernel, `1xxx` access/releases, `2xxx` resources |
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
  CLI, by an existing operator, or by the config's `bootstrap_operators`: a listed principal is
  created as an operator on first login, and every start promotes each listed principal that
  already exists. A demotion in the console therefore lasts only until the next start unless the
  principal is also removed from that list. Publishers are per app (`app_publishers`).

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

In [RELEASES.md](RELEASES.md).

## Resources and accounting

In [RESOURCES-AND-ACCOUNTING.md](RESOURCES-AND-ACCOUNTING.md).

## Operations

- `GET /healthz` (process up) and `GET /readyz` (DB reachable, migrations current, artifact dir
  exists) on every origin, no auth, no detail.
- Shutdown: stop accepting, wait `shutdown_grace_secs` for in-flight requests, flush the egress
  counters (also bounded by `shutdown_grace_secs`), wait up to `shutdown_grace_secs` plus 5 seconds
  for paid owners to drain, then mark still-open paid operations `unresolved` before exit. The
  worst case is 3 × `shutdown_grace_secs` + 5 (65 seconds at the default 20), so Compose and
  Kubernetes allow 70 seconds before they kill the process. A kill before the last step is still
  safe: startup marks operations left `dispatched`, and request rows left `started`, as
  `process_restart`.
- Control database: a pool of 16 connections, a 5-second acquire wait, and a 120-second session
  `statement_timeout` on every connection (`kernel::Kernel::connect`).
- Migrations run before every command except `pack`, `verify-backup` and `check-config`, which
  never touch the database. They run on one connection with a 30-second `lock_timeout` (the
  migration lock or a table lock). Under `serve` they also have a 75-second bound per statement
  and for the whole run: the port opens only after them, and the compose healthcheck
  (`start_period` 30 s, then 5 failed probes 15 s apart) marks the container unhealthy at about
  105 s, before the 180-second wait of `deploy/host/apply-release.sh`. A run that hits a bound
  exits with an error and the deploy rolls back. `middleware migrate` and the other CLI commands
  have no run or statement bound. A migration that needs longer (a large backfill) runs in a
  maintenance window: take a recovery set, stop the running middleware (the old image refuses
  to start on a newer schema, as RECOVERY.md describes), run `middleware migrate` from the new
  image, then promote it. Going back after that is a restore, not a rollback.
- Logs are JSON lines with request id, origin, route template, status, latency, app, release,
  principal id, resource id, operation id. Never bodies, prompts, model text, SQL rows, documents,
  cookies, tokens or credentials.
- Retention: hourly. Row deletes run in batches of `retention_batch`, repeated until the backlog
  is gone or the statement has run 2 minutes; release directories go at most `retention_batch`
  per run. Request metadata and audit events older than
  `retention_days` are deleted (audit events by `access::prune`), except unresolved operations
  and idempotency records still inside their window. Expired sessions and login flows go too.
  Rejected upload rows go after `retention_days`. They leave no files: a placement that fails
  before the rename removes its staging directory, and server start removes the placed files of
  every `staged` row before it rejects that row. The files of a release
  retired more than `retention_days` ago are removed from `artifacts/<app>/` (a retired release
  never serves or activates again), and its stored manifest is cleared; the row stays for the
  release list and keeps the release id claimed. Active, validated and staged releases keep
  their files and manifests.
- Manifest cache: parsed manifests of servable releases stay in memory up to an estimated
  32 MiB, least recently used evicted first (a manifest near the upload limits is about 10 MiB).
  Concurrent misses for one release share one load, and at most two loads run at once.
- Sign-in cost: an origin serves `/auth/*` or `/_mw/auth/*` only when login is enabled
  (`login`, default on for the management origin, off for app origins; preview never), else
  404. At most 10,000 unexpired login flows per host, so a flood on one host cannot refuse sign-in
  on the console.
- Instance credentials: no container can reach the instance metadata service (hop limit 1 and a
  host forward-drop rule); host scripts use the instance role. A model resource that calls
  Bedrock needs a deliberate host-side credential path first.
- Admission refuses new paid work when free disk is below `min_free_disk_bytes`, and an upload
  unless free disk covers that plus `upload_compressed_bytes` (before receiving) or
  `upload_unpacked_bytes` (before extracting), plus what other uploads in progress have reserved.
- Operator CLI: `middleware <command>` inside the host's middleware container. `app-ensure <app>
  <display_name> <public|protected> [--header-policy file.json]` creates or updates an app,
  `release-stage <app> <archive>` stages a local archive, `release-status <app>` reads the active
  release and `release_version`, and `release-activate <app> <release> --expected-version N`
  activates. Each calls the same function as the matching admin route (same validation,
  transaction and rejection rows), with no session and no authorization check. Trust boundary:
  only root on the host can exec into the container, and the remote paths to root both go through
  SSM and IAM: Run Command through the `middleware-deployer` role, which is limited to this
  instance and the stock shell document and assumable only by the named admin principals, and a
  Session Manager shell (the instance role grants its channels; which principals may call
  `ssm:StartSession` is set by IAM outside this environment). Every action is audited with
  `actor_principal` NULL and `"source": "cli"` in the detail, and staged releases record
  `uploaded_by` NULL. `deploy/publish-frontend.sh` is the non-interactive release path that uses
  it (docs/OPERATIONS.md).
- Backup: `middleware backup` writes a consistent `pg_dump` of the control database and a tar of
  artifacts referenced by it, with a manifest of digests. Restore is a separate procedure in
  `docs/RECOVERY.md`; restored `dispatched` rows become `unresolved`.

## HTTP routes

The route table and request and response shapes are in [HTTP-ROUTES.md](HTTP-ROUTES.md).
