# Changelog

All notable changes to KuroGate will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
- Host pull-to-deploy poller (`deploy/host/pull-update.sh`), systemd service/timer (`deploy/host/kurogate-update.service`, `deploy/host/kurogate-update.timer`), and offline probe suite (`deploy/host/tests/pull-update-probe.sh`).
- Helm chart under `deploy/helm/kurogate` for Kubernetes deployments.
- GitHub Actions CI (`ci.yml`) and multi-arch OCI/Helm release (`release.yml`) workflows.
- `scripts/test-rust.sh` and root `Makefile` for unified local verification.

### Changed

- Primary server CLI binary renamed from `middleware` to `kurogate`, plus updated OpenAPI titles and console branding (`console/src/management/Shell.tsx`).
- Updated `deploy/host/apply-release.sh` to detect the host architecture dynamically (defaulting to `uname -m`, overridable via `MW_PLATFORM`) and accept `io.kurogate.schema` alongside `io.middleware.schema`.
- Updated `scripts/check-docs.sh` and `docs/*.md` to validate standalone repository references (`KUROGATE_*` and `MW_*`).
