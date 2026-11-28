---
name: semoss-feature-port
description: Selective, idiomatic Rust feature porting from SEMOSS Java reference code into KuroGate without copying JVM OOP patterns or string DSLs.
---

# Porting Features from SEMOSS to KuroGate

Use this workflow when building a KuroGate capability inspired by the SEMOSS reference codebase (for example: virtual API keys, OpenAI-compatible gateway endpoints, team/project token budgets, streaming SSE passthrough, or guardrails).

SEMOSS is a source of domain knowledge and edge cases, never a blueprint for Java architecture. Keep KuroGate smaller, strongly typed, and Safe Rust native.

## Non-goals (never port directly)

- Do not port SEMOSS Pixel string commands, Reactor inheritance hierarchies, or JVM reflection patterns.
- Do not port arbitrary Python/R/shell execution engines or ambient admin bypass flags.
- Do not mirror legacy SEMOSS database table names or stringly-typed headers where KuroGate already defines cleaner PostgreSQL schemas (`migrations/`) and typed errors (`crates/kernel/src/error.rs`).

## Stage 0: Scope and reference grounding

1. Locate the target behavior in the SEMOSS reference repo (`Monolith/` Java servlets, filters, engines, or utils).
2. Locate the matching KuroGate crates (`crates/kernel`, `crates/access`, `crates/resources`, `crates/releases`, `crates/server`, `crates/fixtures`) and read `docs/ARCHITECTURE.md`.
3. Write down a short contract before writing code:
   - Public endpoints or CLI commands added
   - Auth/authz boundary (session, bearer key, or OIDC)
   - Database tables/migrations needed (next sequence in `migrations/`)
   - Microdollar or rate/token accounting hooks
   - Out-of-scope parts explicitly skipped

## Stage 1: Extract behavioral invariants and edge cases

Read the SEMOSS reference implementation to answer concrete questions:

- **Auth & identity**: What scopes, expiry checks, IP/host restrictions, or disabled-user states reject a token? Look for subtle ordering checks (validate expiry before quota, constant-time prefix lookup, audit logging on denial).
- **Wire protocol compatibility**: For OpenAI-compatible routes, capture exact SSE event frames (`data: [DONE]`), `usage` object fields, `finish_reason`, error JSON envelope (`error.message`, `error.type`, `error.code`), and model routing headers.
- **Limits & accounting**: Distinguish request rate limits, concurrent streams, input/output token caps, and dollar/microdollar budgets. Handle pre-dispatch reservation vs post-stream settlement when SSE disconnects early.
- **Data normalization**: Identify edge cases SEMOSS accumulated over years (chunked streaming usage missing on early cancel, provider alias resolution, header redaction on errors).

## Stage 2: Design idiomatic Safe Rust

Translate the extracted contract cleanly into KuroGate patterns:

- Keep `unsafe_code = "forbid"` and zero `.unwrap()` calls; propagate domain errors cleanly via `AppError` (`crates/kernel/src/error.rs`).
- Use PostgreSQL transactions and SQLx compile/runtime-verified queries instead of in-memory mutable maps for durable state (keys, budgets, usage, revocations).
- Enforce authorization through `crates/kernel/src/authz.rs` or a scoped key verifier in `crates/access/` before hitting `crates/resources/`.
- Put vendor HTTP wire mapping in `crates/resources/src/model/` behind existing adapter patterns rather than adding parallel abstractions.
- Keep secrets hashed at rest (SHA-256 or HMAC with pepper where applicable; display secret prefixes only once at creation).

## Stage 3: Build tests, fixtures, and console UI

1. Add deterministic test doubles to `crates/fixtures/` if an external upstream behavior is needed offline.
2. Add integration tests in `crates/*/tests/` covering:
   - Success and streaming paths
   - Auth failure (revoked, expired, wrong app/scope, missing header)
   - Budget/quota exhaustion (concurrency, microdollars, token limits)
   - Mid-stream disconnect / cancellation reconciliation
3. Update OpenAPI schemas (`crates/server/src/openapi.rs` and crate `openapi.rs` modules) and run OpenAPI consistency tests.
4. When exposing management flows, update the Preact UI in `console/src/` using existing UI components and styles (`console/src/styles/`), plus `console/test/` unit tests.

## Stage 4: Verify and measure

1. Run the full repository verification:
   ```bash
   make check
   ```
2. Validate local container startup and docs:
   - `make check-docs`
   - `make check-shell`
   - Update `docs/HTTP-ROUTES.md`, `docs/RESOURCES-AND-ACCOUNTING.md`, `docs/ARCHITECTURE.md`, and `CHANGELOG.md` in the same change.
3. For hot gateway paths (SSE relay, auth key lookup, rate limiting), verify allocations stay bounded and measure latency/RSS before and after with representative fixtures before merging.
