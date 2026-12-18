# Changelog

All notable changes to Kurokeep will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0] - 2026-12-18

### Removed

- **KuroGate compatibility aliases and legacy `kgk_` API keys**: Removed `KUROGATE_*` environment fallbacks, the `kurogate` prompt body field, `x-kurogate-*` headers, `kurogate://` MCP URIs, and the `io.kurogate.schema` container label. Legacy API keys return `401 Unauthorized` even when a matching row remains. Stop the old Compose update timer before changing host settings, then promote a manually verified digest with the staged settings. See [the host upgrade procedure](docs/OPERATIONS.md#upgrading-an-existing-compose-host).
  Update saved connection and MCP upstream references to `env:KUROKEEP_CONN_*` and SQL or vector database references to `env:KUROKEEP_*`. Explicit host-level `env:KUROGATE_*` references in `middleware.toml` still read the exact variable named in the file, with no fallback to or from `KUROKEEP_*`. After a direct v0.4.0 upgrade, issue replacement `kkp_` keys.

### Added

- **Quickstart from published images**: `deploy/compose.quickstart.yaml` pulls `ghcr.io/greglum/kurokeep:0.5.0` and the new `ghcr.io/greglum/kurokeep-fixtures:0.5.0` (local sign-in issuer and model doubles, never for production), so a first run needs no compile. `--build` still builds this source tree.
- **Workbench on first run**: The image carries a packed Workbench release at `/app/share/workbench.tar.gz`. The quickstart publishes it, and adds `fixture-model-backup` as the second target of the `chat-demo` route.
- **Bulk approval of upstream MCP tools**: `POST /api/v1/admin/mcp-upstreams/{id}/approve-tools` approves many reviewed tools in one transaction, or none. `GET .../tools` reports `schema_supported`, `schema_error` and `annotations_omitted` for each tool. Upstream sync now rejects a tool whose schema or annotations pass the 64 KiB or 8 KiB limit once their numbers are written out in full, before storing it. For rows already stored, SQL skips `jsonb_pretty` and database transfer above 128 KiB or 16 KiB of `jsonb::text`, and approval and `/mcp` serving enforce the 64 KiB and 8 KiB limits. The Console adds bulk selection and holder pickers.
- **Upstream MCP tools on `/mcp`**: Operators sync an upstream's tools, which pins each definition by SHA-256 (`migrations/2024_mcp_upstream_tools.sql`), approve the reviewed hash, grant each tool to apps and to people or groups, and turn the upstream on. Keys with the new `mcp.call` scope call them as `upstream__<upstream_id>__<tool_name>` behind schema checks, input and output guardrails, and credential echo refusal. A changed definition loses its approval at once. Restores keep these revocations. See [MCP-UPSTREAMS.md](docs/MCP-UPSTREAMS.md).
- **Upstream MCP server registrations**: Operators can list, create, update, and delete upstream MCP server records at `/api/v1/admin/mcp-upstreams` (`migrations/2023_mcp_upstreams.sql`). Endpoints pass the egress URL check, secrets are `env:` or `file:` references shown only as `{ref, set}`, and every change is audited. See [MCP-UPSTREAMS.md](docs/MCP-UPSTREAMS.md).
- **Upstream MCP tool discovery**: `POST /api/v1/admin/mcp-upstreams/{id}/discover` lists a registered upstream's tools once, with bounded reads, the pinned egress client, and metadata-only audit. The Console's **Discover tools** row button calls it. Nothing is stored. See [MCP-UPSTREAMS.md](docs/MCP-UPSTREAMS.md).
- **Host-vended Bedrock credentials**: `credential_process` support and optional Compose settings. See [EGRESS.md](docs/EGRESS.md#host-vended-aws-credentials).
- **OpenAI Responses API (`/v1/responses`)**: Added `POST /v1/responses`, `GET /v1/responses/{id}`, and `DELETE /v1/responses/{id}` (`Authorization: Bearer kkp_...`) supporting JSON and SSE streaming, tool calling, `text.format` structured outputs, capability-gated `reasoning.effort` forwarding (`reasoning.summary` items deferred), opt-in storage via `apps.store_threads` (`store: false` works statelessly), `previous_response_id` chains capped at 64 hops, field-aware PII/secret storage redaction, `apps.threads_generation` fencing, self-erasure `DELETE`, and pre-dispatch billing. Valid `text.verbosity` values are accepted for client compatibility and have no effect on generation.
- **Native Anthropic Messages API (`/v1/messages`)**: Added `POST /v1/messages` (`x-api-key` or `Authorization: Bearer`, failing closed on conflicts) with Anthropic error envelopes, `system` prompts, `tool_use`/`tool_result`, `tools`/`tool_choice`, capability-gated `thinking` config forwarding (streamed thinking blocks and image/PDF blocks deferred), routing failover, guardrails, and JSON or Anthropic SSE streaming across OpenAI-compatible, Anthropic, Gemini, and Bedrock adapters. Added configurable `[limits].model_max_items`.
- **Console API key quickstart**: Updated `console/src/management/ApiKeysView.tsx` to show how to list models available to the key and filter curl quickstart snippets by the key's scopes.
- **OpenTelemetry GenAI (`gen_ai.*`) tracing and metrics**: Added optional `[telemetry]` OTLP/HTTP JSON exporter (`crates/resources/src/telemetry/`) and W3C Trace Context (`traceparent` / `tracestate`) handling (`crates/kernel/src/trace_context.rs`), emitting metadata-only nested spans across model `chat`/`embeddings`/`decide`, `thread.turn`, MCP `execute_tool`, `sql.query`, and `search.query`/`vector.search`, forwarding `traceparent` to outbound HTTP providers, exporting cumulative GenAI histograms (`gen_ai.client.token.usage`, `gen_ai.client.operation.duration`, `gen_ai.server.time_to_first_token`) and `kurokeep.cost.micros`, and reporting `kurokeep_telemetry_dropped_total` in `/api/v1/admin/metrics`.
- **Request diagnostics, consolidated overview, and connection probes** (PR #137): Added per-request attempt and guardrail diagnostic traces on `GET /api/v1/admin/requests/{id}` (`migrations/2031_request_diagnostics.sql`), a single-call `GET /api/v1/admin/overview` route (`crates/resources/src/admin_overview.rs`), `POST /api/v1/admin/connections/probe` (`crates/resources/src/connection/probe.rs`), and Console request-detail UI (`console/src/management/RequestDetail.tsx`).
- **Scoped operator bearer tokens (`kko_`)** (PR #138): Added hashed `kko_` operator bearer tokens (`migrations/2032_operator_tokens.sql`, scopes `admin.read`, `metrics.scrape`, `releases.publish`, `admin.ops`) enforced by an explicit `(Method, Path)` allowlist (`crates/access/src/operator_bearer.rs`), mint/list/revoke and self-revoke endpoints, `bootstrap-operator` and `mint-operator-token` CLI commands (`crates/server/src/cli.rs`), and Console management (`console/src/management/OperatorTokensView.tsx`).
- **Passive circuit breakers, lowest-latency routing, and Anthropic `count_tokens`** (PR #139): Added passive upstream target health tracking and EWMA latency ordering (`migrations/2033_route_lowest_latency.sql`, `crates/resources/src/routing/health.rs`) with `lowest_latency` routing in Console (`console/src/management/RoutingView.tsx`), added `POST /v1/messages/count_tokens` (`crates/resources/src/anthropic_gateway/count_tokens.rs`), attached rate-limit headers on `429` responses (`crates/access/src/api_key_auth.rs`), and committed `docs/openapi-operator.json`.

### Changed

- **Renamed project to Kurokeep**: Updated the server binary (`kurokeep`), Console UI branding, container metadata (`io.kurokeep.schema`), Helm chart (`deploy/helm/kurokeep`), systemd units (`deploy/host/kurokeep-update.service`, `deploy/host/kurokeep-update.timer`), CSV export headers/filenames (`X-Kurokeep-Truncated`, `kurokeep-requests.csv`, `kurokeep-audit.csv`), routing headers (`x-kurokeep-route`, `x-kurokeep-model`), MCP server/URI scheme (`kurokeep://`), and Prometheus metric names (`kurokeep_*`). Host paths and filenames (`/srv/middleware`, `/etc/middleware`, `/var/lib/middleware`, `middleware.toml`), PostgreSQL roles and databases (`mw_control`, `mw_resources`, `mw_sql_reader`, `mw_vector_reader`), and the `/_mw/*` and `x-mw-*` platform namespace are intentionally kept for in-place upgrade compatibility.
- **API key prefix (`kkp_...`) and secret env prefixes (`KUROKEEP_*`)**: Migration `migrations/2021_api_key_prefix.sql` allows issuing virtual API keys with the `kkp_...` prefix. The primary connection and database secret prefixes are `env:KUROKEEP_CONN_*` and `env:KUROKEEP_*`, with `MW_*` compatibility. Use `KUROKEEP_CONFIG` for the config path and `x-kurokeep-prompt` or `kurokeep` to bind prompts.
- **Public API contracts and Prometheus semantics**: Aligned cursor-paged `{items, next_cursor}` admin routes and bounded unpaged `{items}` routes (`api-keys`, `routes`, `prompts`, `guardrails`, `budgets/{app}/principals`, `usage`) across [HTTP-ROUTES.md](docs/HTTP-ROUTES.md), standardized `201 Created` on admin create endpoints (returning `200` with `changed: 0` on existing corpus grants), normalized RFC 6901 JSON body `.field` pointers (keeping OpenAI `param` normalization and omitting body `.field` on GET query and DELETE path errors), and separated monotonic in-memory process counters (`kurokeep_*_total`) from retained-window PostgreSQL gauges (`kurokeep_retained_*`).
- **Bedrock adapter parity and managed search filter pre-validation**: Enforced Bedrock response caps, strict stop-reason/EOF handling, empty tool `{}` completion, and embedding dimension/finite checks; validated Azure AI Search and Vertex AI Search filters before opening paid reservation transactions.
- **Gateway sampling parity, metrics caching, DR token purge, and `serde_json` bump** (PR #137, PR #138, PR #139): Standardized adapter sampling checks and `-0.0` canonicalization (`crates/resources/src/model/sampling.rs`, `crates/resources/src/capabilities/checks.rs`), added a bounded retained Prometheus metrics cache (`crates/resources/src/metrics.rs`), purged restored `operator_tokens` in `deploy/host/recovery-copy.sh`, and updated `serde_json` to `1.0.157` for `RUSTSEC-2026-0649`.

### Fixed

- `/v1/responses` keeps the Gemini thought signature on function calls in JSON and SSE output, storage, and echoed items, so a tool-result continuation sends it back to the resource that issued it.
- Guardrail policies now scan thought signatures on input and output: `block` and `redact` refuse a match, `audit` records it. A bad streamed fragment now drops the whole signature from collected responses and `/v1/responses` streams.
- Ids generated for `/v1/responses` message and function call items, and for Gemini calls without an id, no longer carry random digits. Some random digits looked like a card number, so storage redaction refused a response that had already been billed, and a card guardrail could refuse the call id. Ids in the old format are still accepted and scanned as before.
- Database recovery now revokes each restored API key that is revoked or missing in the live database, so a key revoked after the backup stays revoked. See [RECOVERY.md](docs/RECOVERY.md).
- Retention now clears the stored document text of an interrupted ingest once its retry window has passed. Billing stays as recorded, and a late provider answer stores nothing. See [RESOURCES-AND-ACCOUNTING.md](docs/RESOURCES-AND-ACCOUNTING.md).
- Database recovery now keeps an app's conversation-storage opt-out made after the backup, and an off/on cycle no longer makes older stored responses readable again. See [RECOVERY.md](docs/RECOVERY.md).
- Database recovery now keeps guardrail locks imposed after the backup, to their original expiry, so a locked caller stays locked. It refuses a backup that cannot hold such a lock. See [RECOVERY.md](docs/RECOVERY.md#guardrail-locks).
- Enforced a single server per control database and a shared namespace for model routes and resources. Managed search rechecks access before committing a reservation.
- The usage summary now returns `held_cost_micros`, and the Console allowance warning counts it as admission does. An app whose cost limit is fully held no longer looks unused.
- `/v1/messages` no longer counts cached input twice: final `input_tokens` is now the uncached part, as in the Anthropic API. Accounting is unchanged.
- Kept Console focus through pending actions and streaming, associated validation errors with their fields, and isolated fresh browser test runs.
- The Workbench no longer shows or sends a model a rounded 64-bit integer from SQL, and **Answer with sources** tells the model when the SQL facts are partial.
- A prompt that Gemini blocks for safety or policy now finishes as `content_filter` with its reported usage instead of failing as an upstream error. See [ADAPTERS.md](docs/ADAPTERS.md).
- Required CI on the tagged commit before publication and documented how to preserve Kubernetes storage during the chart rename.
- Usage breakdowns no longer count a successful idempotent retry (`duplicate`) as an error. It still counts as a request and adds no charge.
- `pull-update.sh` now reads `VERIFY_COSIGN`, `COSIGN_KEY`, and the Cosign identity settings from `site.env` when the environment does not set them. `VERIFY_COSIGN` and `DRY_RUN` must be `0` or `1`; any other value, such as `true`, now stops the update instead of silently skipping verification.
- Kubernetes and Helm app pods no longer mount `sql_reader_url`; only the PostgreSQL init script reads it.
- Opening a subpath-mounted Console without its trailing slash, such as `/platform`, now redirects to `/platform/` and keeps the query string. It previously loaded the page but not its assets.
- `recovery.sh drill` and `restore` now fail when the backup manifest lists an invalid release. Before, only the releases listed ahead of it were checked and the copy could still be marked ready to promote.
- MCP `model__*` results now carry the normalized `finish_reason` in `structuredContent`, so a caller can tell an answer cut off by `max_tokens` (`length`) from a complete one (`stop`).
- Console Operations Requests filter and CSV export now include model route aliases and `_unknown` resources (`console/src/management/Records.tsx`, `console/src/management/recordFilters.ts`, PR #136).

## [0.4.0] - 2026-11-28

### Added

- Capability-gated structured outputs (`response_format`: `text`, `json_object`, and bounded `json_schema`) and OpenAI native token usage details (`prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens`, preserving explicit zeros clamped to parent totals) on `POST /v1/chat/completions`, with priority-ordered input and decoded-JSON output guardrails across JSON and SSE and preserved legacy idempotency hashes when `response_format` is absent.
- OpenAI `encoding_format: "base64"` (IEEE 754 little-endian `f32`) on `POST /v1/embeddings` with finite-float validation, plus app input guardrails across both `POST /v1/embeddings` and `POST /_mw/api/v1/models/{resource}/embed`.
- OpenAI `GET /v1/models/{model}` single-model and route-alias retrieval sharing `(key scopes ∩ effective grants ∩ current revision capabilities)` discovery with `GET /v1/models` and returning a uniform `404` OpenAI error on unknown, invalid, out-of-scope, or ungranted IDs.
- Interactive `resource` and `outcome` request filters, printable-token audit filters (preserving exact-match filtering for long stored `target_id` values with bounded audit export receipts), 7d/30d/90d export window selectors, and synchronized filtered CSV export parity in Console `Records` (`admin_ledger.rs`, `admin_export.rs`, `admin_audit.rs`, `recordFilters.ts`).
- Console Prompt Revision History table, accessible two-revision bounded LCS diff viewer (collapsed context runs, field-by-field variable comparison, semantic `+`/`-` markers, 200-row initial bound, forced-colors support), and lossless `Load into editor` restore workflow preserving variable `required`, `default`, and `description` declarations (`promptDiff.ts`, `PromptRevisionHistory.tsx`, `CreatePromptForm.tsx`, `PromptRenderPreview.tsx`).
- Capability-aware model routing failover and weighted fallback on `POST /v1/chat/completions` (`routing/runtime.rs::resolve_authorized_candidates`, `openai_gateway/chat.rs`), skipping targets that lack requested `tools` or `response_format` capabilities before reservation while preserving route-scoped idempotency conflict and replay checks.
- Input guardrails and pre-guardrail authorization on `POST /_mw/api/v1/models/{resource}/decide` (`decide/mod.rs`), extending input guardrails across all direct inference endpoints (`POST /v1/chat/completions`, `POST /v1/embeddings`, `POST /_mw/api/v1/models/{resource}/generate`, `POST /_mw/api/v1/models/{resource}/embed`, `POST /_mw/api/v1/models/{resource}/decide`, `POST /_mw/api/v1/threads/{id}/turns`, and MCP `model__*`; internal vector-search query embedding does not run direct model-endpoint input guardrails).

### Changed

- `POST /v1/embeddings` idempotency hashing now includes `dimensions` and `encoding_format` whenever `dimensions` is explicitly set or `encoding_format` is `"base64"`. Default `"float"` requests without explicit `dimensions` retain the legacy `(model, inputs)` hash, while clients retrying an in-flight request that specified `dimensions` with the same `Idempotency-Key` across a `0.3.0` to `0.4.0` upgrade may receive `409 idempotency_conflict`.

### Fixed

- Pre-guardrail grant authorization across `/v1/chat/completions`, `/v1/embeddings`, `/_mw/api/v1/models/{resource}/generate`, `/_mw/api/v1/models/{resource}/embed`, `/_mw/api/v1/models/{resource}/decide`, and MCP `model__*` (preventing unauthorized callers from probing policies or accumulating guardrail hits/lockouts), plus `generate.rs` output-policy loading after authorization and a pre-guardrail current-revision `model.decide` capability check in `decide/mod.rs` to reject stale grants whose revision lost `model.decide`.
- Propagated `requests::admit` errors on duplicate replay branches in `openai_gateway/chat.rs`, `threads/turn.rs`, and `decide/mod.rs` so revoked grants cannot return HTTP 200 duplicate receipts, and deferred non-blocking (`audit`/`redact`) `decide` guardrail hit recording until reservation ownership is won so retries and concurrent first attempts do not double-count hits (blocking rules continue to record hits immediately on refusal).
- Charged `max(original_len, redacted_len)` across all guardrail input and output byte-budget accounting (`runtime.rs`, `tool_json.rs`), validated non-negative and non-overflowing embedding token counts in `embed::own` and `model/bedrock.rs`, and preserved valid reported usage in `Terminal::unresolved` when rejecting non-finite embedding vectors.
- App Workbench accessibility polish: wrapped `.tabs` cleanly at 320px, added unique `(message N)` labels on repeated branch buttons, used `Highlight` borders for pressed buttons in forced-colors mode to preserve `:focus-visible` outlines, added `aria-describedby` composer hints, and standardized required variable and `Command+Enter` copy.
- Decoupled `decide/mod.rs` from `generate.rs` by importing `End` directly from `crate::ledger` and removed the unused re-export.

## [0.3.0] - 2026-11-28

### Added

- Native tool and function-calling passthrough on `POST /v1/chat/completions` (`tools`, `tool_choice`, `parallel_tool_calls`, assistant `tool_calls`, and `role: "tool"` messages) across OpenAI-compatible, Anthropic, Gemini, Bedrock, and Fixture adapters, with strict turn pairing (`ToolPairingValidator`), fail-closed `422 unsupported_capability` on unsupported providers/constraints, and token-preserving decoded JSON tool guardrails under the shared 2 MiB budget.
- Accounted runtime document ingestion and corpus management (`migrations/2019_corpus_ingest.sql`, `/api/v1/admin/resources/{id}/documents*`, dedicated `mw_vector_writer` role, transactional outbox `corpus_ingest_jobs`, persistent `vec.ingest_receipts`, exclusive mutable-store ownership, destination-bound delete tombstones, deterministic UTF-8 chunking, and Console `CorpusIngest` UI).
- Opt-in persistent multi-turn conversation threads per app and principal (`migrations/2020_threads.sql`, `apps.store_threads` default `false`, `apps.threads_generation` opt-out fencing, `/_mw/api/v1/threads*`, branching turns over SSE with mandatory storage PII/secret redaction, `FOR SHARE` grant locking, idempotent retry handling, pre-dispatch client-disconnect cancellation without charge, self-erasure even after opt-out or grant loss, Console `Apps` toggle, and Workbench `Threads` UI).
- Operator latency and daily spend telemetry on `GET /api/v1/admin/usage/breakdown` (`summary`, `ok_requests`, `p50_ms`, `p95_ms`, and UTC `by_day` rollups excluding in-flight `started` rows from error counts), retained-window Prometheus duration gauges (`kurogate_request_duration_ms_sum/count`) and `kurogate_stored_threads`, plus Console `Usage` window/app filters and daily activity table.
- CSRF-protected, SQL-bounded, audited RFC 4180 CSV metadata exports (`POST /api/v1/admin/requests/export` and `POST /api/v1/admin/audit/export`) with ASCII and full-width/Unicode spreadsheet formula-injection neutralization (`kernel::csv`), 4 MiB byte cap, `X-KuroGate-Truncated` header, and Console `Records` export controls.

### Fixed

- Console accessibility, contrast, keyboard focus, and 320px/1280px responsive layout across all management views: fixed initial prompt-inspect null crash and mid-save draft overwrite in `PromptsView`, removed `'none'` loader-key sentinel collisions, aligned scope/detector checkboxes, converted `Corpora` and `CorpusIngest` to responsive `<DataTable>` layouts, wrapped file inputs cleanly at 320px, and added descriptive visually-hidden row action labels.
- Removed anonymous PostgreSQL volume leak in `scripts/test-rust.sh` (`docker rm -f -v`) and deduplicated `kernel::optional_sql` across `access` and `resources`.

## [0.2.0] - 2026-11-28

### Added

- Per-key tokens-per-minute (TPM) limits (`api_keys.tpm_limit`), per-principal monthly token and microdollar budgets (`principal_budgets`, `/api/v1/admin/budgets/{app}/principals*`), and Prometheus `kurogate_budget_utilization_ratio` gauges (`migrations/2017_usage_quotas.sql`).
- Cache-read, cache-write, and reasoning token pricing rates across OpenAI, Anthropic, Gemini, and Bedrock, with conservative reservation holds and explicit cost requirements during manual reconciliation when specialized rates apply.
- Group/team RBAC grants (`migrations/2018_groups.sql`, `/api/v1/admin/groups*`, `group_app`, `group_resource`, and `group` corpus grants) enforced across app APIs, OpenAI gateway, MCP, search, and browser prompts, with Console management UI.
- Optional OIDC group membership sync (`oidc.groups_claim`) restricted to pre-created groups, preserving manual memberships, auditing `group_sync.oidc`, and never modifying operator or publisher roles.
- Pre-2018-compatible disaster recovery revocation reconciliation (`deploy/host/revocations-apply.sql`) covering all group tables and membership sources conditionally while keeping legacy revocations mandatory.

### Changed

- Unified output-guardrail buffering and evaluation into `guardrails::output`, removing the `generate <-> guardrails` module cycle and duplicated output loops across app SSE, OpenAI SSE/JSON, and MCP `model__*`.
- Replaced `resources::LIVE` process-global state with an explicit `resources::Handle` returned by `resources::init`.
- Deduplicated `/v1/models` grant discovery through `app_api::granted_resources` (tightening route-alias visibility to require an effective `model.generate` grant on at least one target), unified `/v1/*` and `/mcp` path classification in `kernel::api_key::classify_path`, and switched `/mcp` auth, preview-origin 404, admission 503, and rate-limit refusals to JSON-RPC 2.0 error envelopes.
- Unified Console bounded-integer and prompt placeholder validation in `console/src/lib/validate.ts` and `console/src/management/promptBody.ts`, and removed dead props, refs, and unused struct fields.
- Switched `.github/workflows/release.yml` from single-runner QEMU emulation to parallel native `ubuntu-latest` (`linux/amd64`) and `ubuntu-24.04-arm` (`linux/arm64`) builds merged via `docker buildx imagetools create`, and reclaimed runner disk space in `.github/workflows/ci.yml`.

## [0.1.0] - 2026-11-28

### Added

- Operator Overview gateway and governance summary card (`console/src/management/Overview.tsx`, `console/src/management/overviewSummary.ts`) highlighting active virtual API keys, model routes, prompts, active guardrail lockouts, and 30-day request/spend totals.
- Workbench Prompt Registry template picker (`console/src/app/PromptPicker.tsx`) integrated into `console/src/app/GeneratePanel.tsx` with variable inputs and optional system instruction binding.
- Idempotent demo guardrail policy (`pii-redact-demo`), prompt (`handbook-brief`), and route (`chat-demo`) seeded in `deploy/local/seed/04_workbench_demo.sql`, plus `docs/MCP-AND-GATEWAY.md`.
- Governed Streamable HTTP MCP server (`POST /mcp`, MCP `2025-03-26`) exposing scoped `sql__*`, `search__*`, and `model__*` tools, app-visible prompt registry templates (`prompts/list`, `prompts/get` accessible to valid app-bound keys), and sanitized `kurogate://` metadata resources under virtual API key authentication (`sql.query`, `search.query`, `vector.search`, `model.generate`, `model.embed`).
- Model routing aliases (`migrations/2016_model_routes.sql`, `/api/v1/admin/routes*`) with ordered `failover` and `weighted` strategies, automatic pre-delta failover with idempotency preservation on `/v1/chat/completions`, `x-kurogate-route` / `x-kurogate-model` headers, and Console UI under `Resources -> Routing`.
- Operator per-model / per-key usage breakdowns (`GET /api/v1/admin/usage/breakdown`) rendered in Console Usage, plus Prometheus exposition metrics (`GET /api/v1/admin/metrics`).
- Guardrails pipeline (`migrations/2014_guardrails.sql`, `/api/v1/admin/guardrails*`, linear-time PII/Luhn/prompt-injection/regex engine, dry-run evaluation, metadata-only hit logging, and rolling caller lockouts enforced consistently across `/v1/chat/completions`, `/_mw/api/v1/models/*/generate`, and MCP `model__*` with bounded output buffering when output policies apply).
- Versioned prompt registry (`migrations/2015_prompts.sql`, `/api/v1/admin/prompts*`, `/_mw/api/v1/prompts*`, immutable revisions, bounded `{{var}}` defaults/validation, and `/v1/chat/completions` binding via `kurogate` body field or `x-kurogate-prompt` header).
- Console UI views for Guardrails (`Operations -> Guardrails`) and Prompts (`Resources -> Prompts`), plus API key prefix badges on `Operations -> Requests`.
- Virtual API keys (`api_keys` table, `/api/v1/admin/api-keys*` CRUD + revocation, one-time `kgk_...` plaintext token display, per-key scopes, RPM limits, expiry, and monthly microdollar spend attribution on `resource_requests.api_key_id`).
- OpenAI-compatible gateway endpoints (`GET /v1/models`, `POST /v1/chat/completions` sync + SSE streaming with `stream_options.include_usage`, `POST /v1/embeddings`) authenticated via bearer keys (`api_key_layer`) on management and app origins.
- API keys management tab and one-time token modal/notice inside Console Access view (`console/src/management/ApiKeysView.tsx`).
- Standalone KuroGate repository (`MIT OR Apache-2.0`).
- `KUROGATE_CONFIG` environment variable support (with `MIDDLEWARE_CONFIG` fallback for compatibility).
- `deploy/compose.quickstart.yaml` for 60-second local demo launches using published container images.
- Host pull-to-deploy poller (`deploy/host/pull-update.sh`), systemd service/timer (formerly `kurogate-update.service` and `kurogate-update.timer`, now `deploy/host/kurokeep-update.service` and `deploy/host/kurokeep-update.timer`), and offline probe suite (`deploy/host/tests/pull-update-probe.sh`).
- Helm chart (originally at deploy/helm/kurogate, now `deploy/helm/kurokeep`) for Kubernetes deployments.
- GitHub Actions CI (`ci.yml`) and multi-arch OCI/Helm release (`release.yml`) workflows.
- `scripts/test-rust.sh` and root `Makefile` for unified local verification.

### Changed

- Primary server CLI binary renamed from `middleware` to `kurogate`, plus updated OpenAPI titles and console branding (`console/src/management/Shell.tsx`).
- Updated `deploy/host/apply-release.sh` to detect the host architecture dynamically (defaulting to `uname -m`, overridable via `MW_PLATFORM`) and accept `io.kurogate.schema` alongside `io.middleware.schema`.
- Updated `scripts/check-docs.sh` and `docs/*.md` to validate standalone repository references (`KUROGATE_*` and `MW_*`).
