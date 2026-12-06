# Kurokeep Agent Guide

Canonical instructions for AI coding agents and contributors working in this repository (`CLAUDE.md` imports this file via `@AGENTS.md`; `llms.txt` indexes all docs).

## Core invariants

1. **Zero unsafe Rust**: `unsafe_code = "forbid"` is workspace policy. Never add `unsafe` blocks or suppress Clippy denies (`unwrap_used`, `todo`, `dbg_macro`).
2. **Fail-closed authorization**: Every HTTP route and resource call must pass origin resolution, session/CSRF or bearer API key checks, and capability authorization (`crates/kernel/src/authz.rs`).
3. **Accounting and SSRF safety**: Paid model and managed search calls reserve microdollars idempotently with startup/shutdown reconciliation. Outbound connections check private-network allowlists before dialing (`crates/egress/src/lib.rs`).
4. **No leaked secrets or mocks in prod**: Secrets use `file:` or `env:`. Test/dev doubles live strictly in `crates/fixtures` and never compile into production routes.
5. **Preserve public contracts and migrations**: Check `docs/ARCHITECTURE.md`, `docs/HTTP-ROUTES.md`, `docs/HTTP-ROUTES-APP.md`, and `docs/RESOURCES-AND-ACCOUNTING.md` before changing routes, errors, or tables. Never rewrite existing SQL migrations under `migrations/`; append numbered files (`0xxx` kernel, `1xxx` access/releases, `2xxx` resources; currently up to `migrations/2027_mcp_upstream_protocol_version.sql`).
6. **Keep modules small and cross-stack parity intact**: Keep hand-written source files focused and under 20,000 bytes (5,000 tokens). Keep Console parity constants synced with Rust assertions (`console/src/management/connectionPresets.ts` and `console/src/management/decideContract.ts` against `crates/resources/src/decide/console_parity.rs`).

## Ownership map and security boundaries

| Area | Path | Owns |
| --- | --- | --- |
| Kernel & Authz | `crates/kernel/` | Config, DB pool, origins, CSRF/extractors, audit, `crates/kernel/src/authz.rs` |
| Identity & Keys | `crates/access/` | OIDC + PKCE sessions, roles, groups, `crates/access/src/api_key_auth.rs` |
| App Hosting | `crates/releases/` | Upload limits (`crates/releases/src/upload.rs`), CAS activation, serving, egress |
| Outbound Network Policy | `crates/egress/` | Endpoint validation, address policy, and DNS pinning |
| AI, Data & MCP | `crates/resources/` | Providers, `crates/resources/src/guardrails/`, `crates/resources/src/sql/statement.rs`, search, ledger, `/v1/*`, `/mcp`, `threads`, `ingest` |
| Server Binary | `crates/server/` | Router, shutdown, health/readiness, CLI (`crates/server/src/main.rs`) |
| Test Fixtures | `crates/fixtures/` | Synthetic OIDC issuer and deterministic provider/vector doubles |
| UI Console & App | `console/src/` | `management/` (operator UI), `app/` (Workbench), `components/`, `lib/` |

## Fast inner loop and required checks

Run fast targeted checks while iterating, then run full gates before finishing:

- Format Rust: `make fmt`
- Focused Rust tests (Docker `pgvector` auto-managed): `make test-rust ARGS="-p <crate> <test>"`
- Focused Console checks: `npm --prefix console run typecheck && npm --prefix console run lint && npm --prefix console test`
- Docs link/path/env check: `make check-docs` (note: validates every backticked file path, `MW_*`/`KUROKEEP_*` var, and `make` target in `.md` files, plus image toolchain pins and the migration pointer)
- Full required gate: `make check` (`fmt-check`, `clippy`, `check-rustdoc`, `test-rust`, `test-console`, `check-docs`, `check-shell`)
- Dependency changes (`Cargo.toml` / `Cargo.lock`): `make audit`
- Deploy/packaging changes (`deploy/` or `scripts/`): `make check-shell && make test-probes && make check-kubernetes && make compose-config && make docker-build`
  (`make check-kubernetes` runs `make helm-lint` plus `kubeconform` checks (no cluster, but it downloads schemas) on the kustomization and Helm renders; it needs `kubectl`, `helm`, and `kubeconform`.)

## Style and prose

- Use plain, simple English in docs, comments, commit messages, and summaries.
- Avoid em dashes in original prose.
- Never add `Co-Authored-By` trailers for AI coding assistants in commits.
- When implementing features inspired by external gateways or platforms (`docs/ROADMAP.md`), translate contracts cleanly into PostgreSQL migrations, typed kernel errors (`crates/kernel/src/error.rs`), and deterministic `crates/fixtures` tests.
