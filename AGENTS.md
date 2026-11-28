# KuroGate Agent Guide

Instructions for coding agents working in this standalone repository.

## Core invariants

1. **Zero unsafe Rust**: `unsafe_code = "forbid"` is non-negotiable. Never introduce `unsafe` blocks or bypass workspace Clippy denies (`unwrap_used`, `todo`, `dbg_macro`).
2. **Fail-closed authorization**: Every HTTP route and resource operation must pass origin resolution, CSRF/session or key authentication, and explicit capability authorization (`crates/kernel/src/authz.rs`).
3. **Accounting and SSRF safety**: Paid model and managed search calls reserve microdollars idempotently with reconciliation on error/shutdown. Outbound connections check private-network allowlists before connecting.
4. **No leaked secrets or mocks in prod**: Secrets use `file:` or `env:`. Test/dev doubles belong strictly in `crates/fixtures`, never compiled into runtime paths.
5. **Preserve public contracts**: Check `docs/ARCHITECTURE.md`, `docs/HTTP-ROUTES.md`, and `docs/RESOURCES-AND-ACCOUNTING.md` before changing routes, errors, or database migrations. Never rewrite existing applied SQL migrations under `migrations/`; append new numbered migrations instead.
6. **Keep files focused**: Prefer small, clear Rust modules organized by domain behavior. Never bake domain names, internal account IDs, or credentials into source files or container definitions.

## Style and prose

- Use plain, simple English in docs, comments, commit messages, and summaries.
- Avoid em dashes in original prose.
- Never add `Co-Authored-By` trailers for AI coding assistants in commits.

## Required checks

Before finishing any code change:

```bash
make check
```

When changing dependencies in `Cargo.toml` or `Cargo.lock`, run `make audit`.
When changing deployment scripts, compose files, Dockerfile, or Helm templates, validate scripts with `make check-shell`, run `bash deploy/host/tests/apply-release-probe.sh`, `bash deploy/host/tests/pull-update-probe.sh`, and build the container (`make docker-build`).

## Feature design

KuroGate draws inspiration from established enterprise LLM and MCP gateways (virtual API keys, model rate and token limits, provider abstraction, guardrails, team budgets) while staying small, strongly typed, and Safe Rust native. Translate external gateway patterns into clean PostgreSQL migrations (`migrations/`), typed errors (`crates/kernel/src/error.rs`), and deterministic fixture tests (`crates/fixtures`).
