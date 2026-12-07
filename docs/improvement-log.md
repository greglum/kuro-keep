# Kurokeep Continuous Improvement Log

Canonical record for autonomous continuous improvement waves in this repository. A fresh session can resume directly from this log and git history.

## Baseline (`498586774061cc18843bccedeed0166de7618359`)

- **Default branch**: `main` at `498586774061cc18843bccedeed0166de7618359` (PR #100, `Merge pull request #100 from greglum/chore/followups-ci-and-mcp-docs`)
- **Main CI (`CI`, run `47617843181`)**: Passed across all non-skipped jobs (`Console typecheck, lint, build, and test`, `Repository invariants, spelling, and TOML`, `Docs, shellcheck, and offline host probes`, `Compose, Helm, and cargo audit`, `Docker build and check-config smoke test`, `Rust workspace and preview tests`, `Rust fmt, clippy, and doc links`).
- **Nightly CI (`Nightly Quality & Security`, run `47672515032`)**: Failed on two jobs:
  - `Egress mutation tests`: exited 2 with 4 missed mutants in `crates/egress/src/lib.rs`.
  - `Full Compose E2E and axe-core suite`: failed with `sh: 1: tsc: not found` because `.github/workflows/nightly.yml` ran `e2e-local.sh` without installing `console` dependencies, and `scripts/e2e/checks_releases.py` ran `tsc` without resolving the `.nvmrc` Node toolchain on `PATH`.
- **Local baseline checks**:
  - `make audit`: warned on yanked `pin-project-lite` (`0.2.17`).
  - `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`: emitted 6 doc warnings.

## Open Pull Requests at Baseline

- **PR #74** (`https://github.com/greglum/kurokeep/pull/74`, branch `wave-49/hot-path-perf`, base `9364761`, state `OPEN`, mergeable `CONFLICTING`):
  - Original commit work (`crates/resources/src/guardrails/cache.rs`, `crates/resources/src/routing/authz_parity_tests.rs`, and hot-path cache/routing integration) was superseded by PR #77 (`99d6da1` / `cc44fc5`, `wave-49/hot-path-perf-integrated`, "Continues PR #74 on current main") already merged into `main`.
  - Gemini 4 Neon verified every file in PR #74 (`11` identical in `cc44fc5`, `8` upgraded in `cc44fc5` with DB-backed policy generations, `state.rs` carrying the identical cache field plus merged `main` changes) and ruled PR #74 superseded. Left open for a human to close; later waves may edit `crates/resources/src/decide/mod.rs` and `crates/resources/src/guardrails/`.

## Required Check Commands

- `make check`: runs `fmt-check`, `clippy`, `check-rustdoc`, `test-rust`, `test-console`, `check-docs`, and `check-shell`.
- `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`: enforces zero workspace rustdoc warnings.
- `make audit` and `make deny`: RustSec advisory, yanked crate, ban, license, and source checks.
- `actionlint -shellcheck=shellcheck`, `make test-probes`, `make compose-config`, `make check-kubernetes`: GitHub workflow, host script, Compose, and Helm/`kubeconform` verification (for deploy/script/packaging changes).
- `cargo mutants --in-place --file crates/egress/src/lib.rs --package kurokeep-egress --cargo-arg=--locked --cargo-arg=--lib`: standalone egress mutation gate (must never overlap with another Cargo command; clean `mutants.out` afterward).
- `bash scripts/check-invariants.sh origin/main`: verifies zero migration rewrites and enforces the 20,000-byte source file ceiling.

## Ranked Backlog

1. **Waves 1-24 (Completed)**. See [Wave History](#wave-history) for merged PRs, checks, and reviews.
2. **Wave 25 (Active)**. Consolidate the usage breakdown from 5 Postgres queries to 1. Median latency fell from 7.503958 to 4.936042 ms across all apps and from 4.066291 to 2.888958 ms for one app.

## Decision Log

- **PR #74 handling**: Left PR #74 (`https://github.com/greglum/kurokeep/pull/74`) open because closing existing PRs is outside merge authority. Gemini 4 Neon reviewed `cc44fc5` against PR #74 (`0dcb8f9`) and advised treating PR #74 as superseded by merged PR #77 (`99d6da1` / `cc44fc5`) so Waves 4+ can proceed on `crates/resources/src/decide/mod.rs` and `crates/resources/src/guardrails/`. Verified in source/git history and adopted.
- **GitHub workflow scope**: The local `gh` OAuth token carries `'gist', 'read:org', 'repo'` scopes without `workflow`, so pushing `.github/workflows/nightly.yml` fails with `refusing to allow an OAuth App to create or update workflow`. Dropped `.github/workflows/nightly.yml` from Wave 1 because `scripts/e2e-local.sh` installs `console` dependencies automatically when missing or stale; optional `cache: npm` tuning in `.github/workflows/nightly.yml` is logged as an open item for a human with `gh auth refresh -h github.com -s workflow`.
- **Branching and review policy**: Every wave branches fresh from `origin/main` with one cohesive theme per PR, passes all local gates, receives a fresh independent Gemini 4 Neon review (where Neon did not author the commit), and merges into `main` only after required GitHub CI passes.

## Open Items Requiring Human Scope or Action

- Close superseded PR #74 (`https://github.com/greglum/kurokeep/pull/74`, superseded by merged PR #77 `99d6da1` / `cc44fc5`).
- Optional `.github/workflows/nightly.yml` speed-up (`cache: npm` in `setup-node` plus explicit `npm --prefix console ci`): requires `workflow` OAuth scope (`gh auth refresh -h github.com -s workflow`).

## Wave History

| Wave | PR & Merge SHA | Author | Outcome, Checks & Gemini 4 Neon Review |
| --- | --- | --- | --- |
| 1 | `https://github.com/greglum/kurokeep/pull/101` (`50bbfa05d18b53b02d18a2c57f154ae33276b2e3`) | `claude-opus-5-5` | Closed 4 egress mutants (75 caught, 0 missed), pinned E2E Node and npm ci, bumped yanked pin-project-lite to 0.2.19, and fixed 6 rustdoc warnings. 501/501 Rust, 120/120 Console, 13/13 PR checks, main green. Neon Approve (2 nits fixed). |
| 2 | `https://github.com/greglum/kurokeep/pull/102` (`c655e8a1eb34c954bf7fe47ac7a3b326b9cae9f2`) | `gpt-6.2-sol` | Preserved disabled principals and active guardrail locks across DR UUID changes, with a UUID fallback and legacy snapshot support. 502/502 Rust, 120/120 Console, probes/k8s, 13/13 PR checks, main green. Neon Approve (2 doc fixes, legacy test deferred). |
| 3 | `https://github.com/greglum/kurokeep/pull/103` (`874797887504a796c26b7faad23e85097c893ec6`) | `gpt-6.2-sol` | Made the tools_sync success audit atomic with the upstream save. 503/503 Rust, 120/120 Console, 13/13 PR checks, main green. Neon Approve. |
| 4 | `https://github.com/greglum/kurokeep/pull/104` (`6f58641ea187896b9aac5d16db85de7f0a3fe8aa`) | `gpt-6.2-sol` | Applied output guardrails to model.decide while preserving billing settlement and the 422 guardrail error. 504/504 Rust, 120/120 Console, 13/13 PR checks, main green. Neon Approve (2 doc fixes). |
| 5 | `https://github.com/greglum/kurokeep/pull/105` (`985279e644fdc9c211f204bd2f3959d528d1b37a`) | Peer `21a7725` | Set dev line tables, combined 63 integration binaries into 4 suites, and namespaced test DBs with 300 connections. Builds fell from about 18-25 GiB to 2.7 GiB. 504/504 Rust (16 suites), 120/120 Console, 13/13 PR checks, main green. Neon Approve (comments updated). |
| 6 | `https://github.com/greglum/kurokeep/pull/106` (`db4bb537e3d0739fe584efa94ff48179c3be0e9f`) | `gpt-6.2-sol` | Required positive cache-write pricing for forwarded breakpoints and rejected zero on paid saves, preserving unpriced precedence and private keyless access. 505/505 Rust, 120/120 Console, 13/13 PR checks, main green. Neon Approve (2 doc/comment fixes, check_priced_users deferred). |
| 7 | `https://github.com/greglum/kurokeep/pull/107` (`71fbf90bcd8e64f93f11a5838c3d553013163f2e`) | `gpt-6.2-sol` | Rejected stale policy generations, combined lock and generation checks, reused PolicyCache for embed and MCP, removed unused helpers, and batched guardrail hits. 506/506 Rust, 120/120 Console, probes/k8s, 13/13 PR checks, main green. Neon Approve. |
| 8 | `https://github.com/greglum/kurokeep/pull/108` (`3444befdedaf256b22438cd4d848def3afb064b1`) | `claude-opus-5-5` | Added allocation-free ASCII prefilters. Median checks ran 11.64x faster for clean text, 2.38x for redaction, and 7.46x for tool JSON. 509/509 Rust, 120/120 Console, 0 Gitleaks findings, 13/13 PR checks. Neon Approve (test literals and log wording fixed). |
| 9 | `https://github.com/greglum/kurokeep/pull/109` (`35467451ff7189158c247ee9430a1cc75304df8f`) | `grok-4.7`, `claude-sonnet-5-5`, `gpt-6.2-sol` | Read Workbench limits from capabilities, removed token clamping while typing, showed held costs and 30-day Usage totals, and added cap notices and pending toggle guards. 509/509 Rust, 126/126 Console, 500 KB bundle, 13/13 PR checks, main green. Neon Approve. |
| 10 | `https://github.com/greglum/kurokeep/pull/110` (`97baada7b167ed5c2498d9d0b3b5129d3f49b0ee`) | `gpt-6.2-sol` | Required confirmed paid settlement and release, retried transient lookups, returned 503 on unconfirmed operations, fixed retry telemetry, and blocked unsafe failover. 261/261 resources, 13/13 PR checks, main green. Neon Approve (search telemetry carried into Wave 11). |
| 11 | `https://github.com/greglum/kurokeep/pull/111` (`3be3e2397dddc5918fa813bfb6a6f0eaa3fe3709`) | `gpt-6.2-sol` | Revalidated restricted hits in a read-only repeatable-read transaction, settled managed search before refusal, returned 503 on missing store connections, and compared mixed numbers exactly. 265/265 resources, 13/13 PR checks, main green. Neon Approve (non-blocking nits). |
| 12 | `https://github.com/greglum/kurokeep/pull/112` (`dfa89d6e70ed09c4494b44fa6bfbf9d0bc22361f`) | `gpt-6.2-sol` | Kept larger Gemini usage counts, returned null for missing usage across Responses, Chat Completions, and MCP, and kept Anthropic streaming estimates. 376/376 resources and server, 13/13 PR checks, main green. Neon Approve (2 non-blocking nits). |
| 13 | `https://github.com/greglum/kurokeep/pull/114` (`a0a59d99ff8cdde0a2ec561c0ea8cba6b4ef8bb3`) | `gpt-6.2-sol` | Handled cancellation or shutdown before managed search dispatch and shutdown in flight. Kept reading after post-dispatch disconnects to settle billing. Added unit and Postgres/loopback tests. 272/272 resources, 13/13 PR checks, main green. Neon Approve (2 non-blocking test nits). |
| 14 | `https://github.com/greglum/kurokeep/pull/115` (`439de714fd4063f809c674a78622e3b19cdd9e2a`) | `gpt-6.2-sol` | Committed release validation and the upload success audit in one transaction. Tested blocked claims and rollback retries. 194/194 releases and server, 13/13 PR checks, main green. Neon Approve (1 non-blocking test nit). |
| 15 | `https://github.com/greglum/kurokeep/pull/116` (`0f1027cb3b98a373c2266f1b0047f086069a4bed`) | `gpt-6.2-sol` | Staged the OIDC secret for Compose recreation and 0400 rollback. Checked failed schema, current, and rejected state under the promotion lock. Updated probes and docs. All 4 host probe suites, Compose, Helm/kubeconform, 13/13 PR checks, main green. Neon Approve (3 non-blocking notes). |
| 16 | `https://github.com/greglum/kurokeep/pull/117` (`7135c885c0003bd7826303e4ae4fef2b739dd41a`) | `gpt-6.2-sol` | Rejected case-insensitive dbname overrides and preserved other query options. Capped backups at S3's 5 GB limit and uploaded the archive first and manifest last. Updated backup and recovery probes and docs. All 5 host probe suites, Compose, Helm/kubeconform, 13/13 PR checks, main green. Neon Approve (2 non-blocking notes). |
| 17 | `https://github.com/greglum/kurokeep/pull/118` (`cf34f2d677eba0ddd358f564a020fd252727ff17`) | `gpt-6.2-sol` | Read `capabilities['model.decide'].max_input_chars` in Workbench Decide and added 200-row cap notices in Console. `129/129` Console tests, `500 KB` bundle, `13/13` PR checks, main green. Neon **Approve** (2 low non-blocking UX notes). |
| 18 | `https://github.com/greglum/kurokeep/pull/119` (`f124c2dcbfd0815056eaf7940ddcc3414110f7aa`) | `gpt-6.2-sol` | Confirmed `paid_operations` terminal state under `FOR SHARE` before updating `corpus_ingest_jobs` in `crates/resources/src/ingest/settle.rs`, checked `paid::release` confirmation on pending-job creation failure in `crates/resources/src/ingest/mod.rs`, and added 3 real-Postgres tests in `crates/resources/src/ingest/invalid_usage_tests.rs`. `5/5` `ingest::`, `4/4` `corpus_ingestion`, `13/13` PR checks, main green. Neon **Approve** (2 low non-blocking notes). |
| 19 | `https://github.com/greglum/kurokeep/pull/120` (`82193d143c266b5187d3bdc245d6cf533123178b`) | `gpt-6.2-sol` | Deleted `X-Api-Key` and `Tracestate` in the `(log_fields)` block of `deploy/caddy/Caddyfile` and enforced all six header deletions in `scripts/check-invariants.sh`. Invariants, docs, ShellCheck, Compose config, all 5 host probe suites, `13/13` PR checks, main green. Neon **Approve** (2 low non-blocking notes). |
| 20 | `https://github.com/greglum/kurokeep/pull/121` (`4fdfd0f0bccf4356942d9a8c857161e6ef8a1925`) | `gpt-6.2-sol` | Recorded `"unavailable"` in `requests::finish` in `crates/resources/src/paid.rs` when `paid::release` could not confirm `released_no_charge`. Checked `ReleaseOutcome.confirmed` at all three pre-dispatch `paid::release` call sites in `crates/resources/src/threads/owner.rs` and added a real-Postgres regression test in `crates/resources/tests/it/ledger_confirmation.rs`. `5/5` `ledger_confirmation`, `17/17` `paid`, `5/5` `ingest::`, `13/13` PR checks, main green. Neon **Approve** (2 low non-blocking notes). |
| 21 | `https://github.com/greglum/kurokeep/pull/122` (`c9786aa1daa27b2f500b5b89967e15a23846aa91`) | `gpt-6.2-sol` | Refactored `client_ip` in `crates/kernel/src/context.rs` to use `resolve_client_ip`, match `trusted_proxies` against original and `.to_canonical()` addresses, and return canonical IPs. Canonicalized `client_key` in `crates/access/src/ratelimit.rs` before `/64` masking and added unit tests. `27/27` kernel lib, `17/17` access lib, `13/13` PR checks. Neon **Approve** (2 low non-blocking notes). |
| 22 | `https://github.com/greglum/kurokeep/pull/123` (`8b78a8a5fad3bf9353dae9d5e3ad7b78239d54a5`) | `gpt-6.2-sol` | Enforced app access for request status and app OpenAPI, documented server errors, and tested revocation. `3/3` server `--bins openapi`, `5/5` server `--test it group_rbac`, `13/13` PR checks. Neon Approve. |
| 23 | `https://github.com/greglum/kurokeep/pull/124` (`03e8695500b247b088234231f1287ba84407d141`) | `gpt-6.2-sol` | Configured `ecr-login` in `DOCKER_CONFIG` for ECR polling in `deploy/host/pull-update.sh`. `18/18` pull-update probes, all 5 host probe suites, docs, ShellCheck, Compose, invariants, and `13/13` PR checks passed. Neon **Approve** (2 low non-blocking notes). |
| 24 | `https://github.com/greglum/kurokeep/pull/125` (`ad41bbf0f93563fe4da4da4ee5c3bfefacbeb5a0`) | `gpt-6.2-sol` | Dropped the redundant `resource_requests_api_key_idx` in `migrations/2028_drop_redundant_request_api_key_index.sql`. Invariants, docs, ShellCheck, analytics Postgres tests, Upgrade DB from base migrations, Squawk CI, and `13/13` PR checks passed. Neon **Approve**. |

### Wave 25 (Active)

- **Branch** `wave-25/consolidate-usage-breakdown-queries` (from `origin/main` `ad41bbf0f93563fe4da4da4ee5c3bfefacbeb5a0`).
- **Author model** `gpt-6.2-sol`.
- **Change** Build the full usage breakdown in one statement with one snapshot and one materialized request window. Preserve idle keys, null percentiles, and result limits. Add tie-breakers where the previous sort keys left the order unspecified.
- **Benchmark** Postgres 17.11 in the pinned `deploy/compose.yaml` pgvector image. Applied all 39 migrations and ran `ANALYZE` after seeding 5,000 requests, 4,533 paid operations, 20 keys (8 idle), and 200 guardrail hits across five apps. Each timing covers the prepared statements and result transfer over loopback for a 30-day window, after 20 warm-ups, with 101 runs per version and filter. Shared buffer hits sum the root plan's hit blocks for each statement from `EXPLAIN (ANALYZE, BUFFERS)`.
- **Output parity** Exact JSON matched across all apps, for `app-alpha`, and for `app-idle`. The idle app had zero requests and four idle keys with zero totals and null percentiles.
- **Review and merge** Pending.
- **Next** Run fresh discovery sweeps after Wave 25. `D1` and `check_priced_users` cache-write pricing parity remain deferred. Stop after 3 consecutive waves find no improvement worth a PR.

| Filter | Statements before to after | `resource_requests` scans before to after | Shared buffer hits before to after | Median latency (ms) before to after | Lower latency |
| --- | --- | --- | --- | --- | --- |
| All apps | 5 to 1 | 4 to 1 | 801 to 204 | 7.503958 to 4.936042 | 34.2208% |
| `app-alpha` | 5 to 1 | 4 to 1 | 801 to 204 | 4.066291 to 2.888958 | 28.9535% |
| `app-idle` | 5 to 1 | 4 to 1 | 210 to 7 | Not timed | |
