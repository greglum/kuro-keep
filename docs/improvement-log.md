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

1. **Wave 1 (Completed, PR #101 merged)**: CI, egress mutation tests, supply chain, and rustdoc cleanliness
   - Merged in `50bbfa05d18b53b02d18a2c57f154ae33276b2e3` (`https://github.com/greglum/kurokeep/pull/101`).
2. **Wave 2 (Completed, PR #102 merged)**: DR identity recovery for operator restrictions and lockouts
   - Merged in `c655e8a1eb34c954bf7fe47ac7a3b326b9cae9f2` (`https://github.com/greglum/kurokeep/pull/102`).
3. **Wave 3 (Completed, PR #103 merged)**: Atomic `mcp_upstream.tools_sync` success audit
   - Merged in `874797887504a796c26b7faad23e85097c893ec6` (`https://github.com/greglum/kurokeep/pull/103`).
4. **Wave 4 (Completed, PR #104 merged)**: `model.decide` output guardrails
   - Merged in `6f58641ea187896b9aac5d16db85de7f0a3fe8aa` (`https://github.com/greglum/kurokeep/pull/104`).
5. **Wave 5 (Completed, PR #105 merged)**: Shrink dev Rust build footprint and consolidate integration test binaries
   - Merged in `985279e644fdc9c211f204bd2f3959d528d1b37a` (`https://github.com/greglum/kurokeep/pull/105`).
6. **Wave 6 (Completed, PR #106 merged)**: Prompt-cache positive `cache_write_micros_per_mtok` guard
   - Merged in `db4bb537e3d0739fe584efa94ff48179c3be0e9f` (`https://github.com/greglum/kurokeep/pull/106`).
7. **Wave 7 (Completed, PR #107 merged)**: `PolicyCache` generation hardening, consolidation, and batch hit recording
   - Merged in `71fbf90bcd8e64f93f11a5838c3d553013163f2e` (`https://github.com/greglum/kurokeep/pull/107`).
8. **Wave 8 (Completed, PR #108 merged)**: Allocation-free guardrail prefilter (`TextHints`)
   - Merged in `3444befdedaf256b22438cd4d848def3afb064b1` (`https://github.com/greglum/kurokeep/pull/108`).
9. **Wave 9 (Completed, PR #109 merged)**: Console and Workbench UX fixes
   - Merged in `35467451ff7189158c247ee9430a1cc75304df8f` (`https://github.com/greglum/kurokeep/pull/109`).
10. **Wave 10 (Completed, PR #110 merged)**: Confirm ledger settlement and release across all paid owners
    - Merged in `97baada7b167ed5c2498d9d0b3b5129d3f49b0ee` (`https://github.com/greglum/kurokeep/pull/110`).
11. **Wave 11 (Completed, PR #111 merged)**: Fail-closed search authorization revalidation and hit precision
    - Merged in `3be3e2397dddc5918fa813bfb6a6f0eaa3fe3709` (`https://github.com/greglum/kurokeep/pull/111`).
12. **Wave 12 (Completed, PR #112 merged)**: Gemini usage pairing and missing provider usage preservation
    - Merged in `dfa89d6e70ed09c4494b44fa6bfbf9d0bc22361f` (`https://github.com/greglum/kurokeep/pull/112`).
13. **Wave 13 (Completed, PR #114 merged)**: Managed search cancellation and shutdown hygiene
    - Merged in `a0a59d99ff8cdde0a2ec561c0ea8cba6b4ef8bb3` (`https://github.com/greglum/kurokeep/pull/114`).
14. **Wave 14 (Completed, PR #115 merged)**: Atomic release validation and upload audit
    - Merged in `439de714fd4063f809c674a78622e3b19cdd9e2a` (`https://github.com/greglum/kurokeep/pull/115`).
15. **Wave 15 (Completed, PR #116 merged)**: Host promotion OIDC secret and lock-held state atomicity
    - Merged in `0f1027cb3b98a373c2266f1b0047f086069a4bed` (`https://github.com/greglum/kurokeep/pull/116`).
16. **Wave 16 (Completed, PR #117 merged)**: Host DR dbname guard and S3 backup cap and upload ordering
    - Merged in `7135c885c0003bd7826303e4ae4fef2b739dd41a` (`https://github.com/greglum/kurokeep/pull/117`).
17. **Wave 17 (Active)**: Console Decide limits and 200-row endpoint cap notices
    - Read `capabilities['model.decide'].max_input_chars` in `console/src/lib/types.ts`, `console/src/app/modelLimits.ts`, `console/src/app/DecidePanel.tsx`, and `console/test/modelLimits.test.ts`, and add 200-row cap notices in `console/src/management/Usage.tsx`, `console/src/management/Overview.tsx`, `console/src/management/PrincipalBudgets.tsx`, and `console/src/app/PromptPicker.tsx`.
18. **Wave 18+: Ingest settlement check and fresh discovery waves**
    - Queue: `crates/resources/src/ingest/settle.rs` `finished.changed` check noted in Neon PR #110 review, then fresh full-codebase discovery sweeps with Gemini 4 Neon (`D1` deferred). Continue until 3 consecutive waves with Gemini 4 Neon find no improvement worth a PR.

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
| 1 | `https://github.com/greglum/kurokeep/pull/101` (`50bbfa05`) | `claude-opus-5-5` | Closed all 4 `kurokeep-egress` mutants (`75 caught, 0 missed`), pinned E2E `.nvmrc` Node + `npm ci`, bumped yanked `pin-project-lite` (`0.2.19`), cleared 6 rustdoc warnings. `501/501` Rust, `120/120` Console, `13/13` PR checks, main green. Neon **Approve** (2 nits fixed). |
| 2 | `https://github.com/greglum/kurokeep/pull/102` (`c655e8a1`) | `gpt-6.2-sol` | Carried `principals.off` and `guardrail_locks.active` across DR UUID changes via `(issuer, subject)` + plain-UUID fallback; kept pre-2014/2020 snapshot SQL safe. `502/502` Rust, `120/120` Console, probes/k8s, `13/13` PR checks, main green. Neon **Approve** (2 doc fixes; skipped synthetic legacy lock JSON test). |
| 3 | `https://github.com/greglum/kurokeep/pull/103` (`87479788`) | `gpt-6.2-sol` | Made `mcp_upstream.tools_sync` success audit atomic inside `store::save`'s Postgres transaction. `503/503` Rust, `120/120` Console, `13/13` PR checks, main green. Neon **Approve** (skipped redundant unit DB re-query). |
| 4 | `https://github.com/greglum/kurokeep/pull/104` (`6f58641e`) | `gpt-6.2-sol` | Applied output guardrails to `model.decide` against `d.envelope()`, preserving billing settlement and `422` `field: guardrail`. `504/504` Rust, `120/120` Console, `13/13` PR checks, main green. Neon **Approve** (2 doc fixes; skipped duplicate `audit` integration row). |
| 5 | `https://github.com/greglum/kurokeep/pull/105` (`985279e6`) | Peer `21a7725` | Added `[profile.dev]` `line-tables-only`, consolidated 63 integration binaries into 4 `tests/it/main.rs` suites (`--test it <filter>`), namespaced `$CARGO_PKG_NAME` DBs (`max_connections=300`), cut build footprint ~18-25 GiB -> 2.7 GiB. `504/504` Rust (16 suites), `120/120` Console, `13/13` PR checks, main green. Neon **Approve** (comment updates; kept `dev-full` dep `debug = false`). |
| 6 | `https://github.com/greglum/kurokeep/pull/106` (`db4bb537`) | `gpt-6.2-sol` | Required `cache_write_micros_per_mtok > 0` for `forwards_breakpoints`, rejected explicit `0` on paid saves while preserving `!priced` precedence and private keyless exemption. `505/505` Rust, `120/120` Console, `13/13` PR checks, main green. Neon **Approve** (2 doc/comment fixes; left `check_priced_users` unchanged). |
| 7 | `https://github.com/greglum/kurokeep/pull/107` (`71fbf90b`) | `gpt-6.2-sol` | Rejected regressed generations in `PolicyCache::for_app_at`, coalesced `check_lock_and_generation`, consolidated `embed`/MCP onto `PolicyCache`, deleted dead pool-only helpers, batched `guardrail_hits` via `UNNEST`. `506/506` Rust, `120/120` Console, probes/k8s, `13/13` PR checks, main green. Neon **Approve** (trimmed Wave 8 note). |
| 8 | `https://github.com/greglum/kurokeep/pull/108` (`3444befd`) | `claude-opus-5-5` | Added allocation-free `TextHints` ASCII prefilters (`11.64x` clean p50: `41,708 -> 3,583 ns`; `2.38x` redact p50: `28,750 -> 12,083 ns`; `7.46x` tool JSON p50). `509/509` Rust, `120/120` Console, `gitleaks` `0` leaks (`concat!` on test literals), `13/13` PR checks. Neon **Approve** (`0` blocking; fixed test literals + log wording; kept eager cross-segment scan). |
| 9 | `https://github.com/greglum/kurokeep/pull/109` (`35467451`) | `grok-4.7`, `claude-sonnet-5-5`, `gpt-6.2-sol` | Read Workbench `max_tokens`/`max_input_chars` from `capabilities['model.generate']`, removed mid-keystroke token clamping, showed `held_cost_micros` and conditional summary notice in Usage, read 30d totals from `breakdown.summary`, added cap notices and pending toggle guards. `509/509` Rust, `126/126` Console, `500 KB` bundle, `13/13` PR checks, main green. Neon **Approve**. |
| 10 | `https://github.com/greglum/kurokeep/pull/110` (`97baada7`) | `gpt-6.2-sol` | Replaced unconfirmed `ledger::finish_and_record` with `#[must_use]` `FinishOutcome` and `ReleaseOutcome`, retried transient lookup errors, enforced fail-closed `503` `unavailable` across `embed`, `decide`, `search::managed`, `generate_owner`, and `paid::release`, fixed retry-after-commit telemetry, and blocked unsafe gateway failover. `261/261` local `resources` tests, `13/13` PR checks (full workspace + Console), main green. Neon **Approve** (non-blocking nits; `search::managed` telemetry nit folded into Wave 11). |
| 11 | `https://github.com/greglum/kurokeep/pull/111` (`3be3e239`) | `gpt-6.2-sol` | Tracked `Hit.restricted`, added `REPEATABLE READ READ ONLY` `revalidate_search_access` (`ORDER BY document_id COLLATE "C"`) across pgvector, store, and managed search tiers (settling managed billing before post-answer refusal), returned `503` on missing store connections, and added exact `cmp_int_f64` comparisons in `crates/resources/src/search/hit_check.rs`. `265/265` local `resources` tests, `13/13` PR checks, main green. Neon **Approve** (non-blocking nits). |
| 12 | `https://github.com/greglum/kurokeep/pull/112` (`dfa89d6e`) | `gpt-6.2-sol` | Paired Gemini `Native::counts` with `keep_larger` `UsageSnapshot` in `crates/resources/src/model/gemini.rs`; preserved missing provider usage (`Option<i64>`) through `crates/resources/src/guardrails/output.rs` so `/v1/responses`, `/v1/chat/completions`, and MCP emit `null` instead of `0` while keeping Anthropic streaming input estimates intact. `376/376` local `resources`+`server` tests, `13/13` PR checks, main green. Neon **Approve** (2 non-blocking nits). |
| 13 | `https://github.com/greglum/kurokeep/pull/114` (`a0a59d99`) | `gpt-6.2-sol` | Added `ClientGone`, `ShutdownBeforeSend`, `Shutdown`, and `request_outcome` in `crates/resources/src/search/managed/call.rs`; propagated pre-send cancellation/shutdown and in-flight shutdown in `crates/resources/src/search/managed/mod.rs` while keeping post-send disconnects reading to settlement; added unit and Postgres/loopback tests in `crates/resources/src/search/managed/tests.rs`. `272/272` local `resources` tests, `13/13` PR checks, main green. Neon **Approve** (2 low non-blocking test nits skipped). |
| 14 | `https://github.com/greglum/kurokeep/pull/115` (`439de714`) | `gpt-6.2-sol` | Committed `releases.state = 'validated'` and the `release.upload` success audit inside one Postgres transaction in `crates/releases/src/stage.rs`, removed the separate audit call from `crates/releases/src/upload.rs`, and added blocked-claim and trigger-rollback retry tests in `crates/releases/tests/it/restart.rs`. `194/194` local `releases`+`server` tests, `13/13` PR checks, main green. Neon **Approve** (1 low non-blocking test nit skipped). |
| 15 | `https://github.com/greglum/kurokeep/pull/116` (`0f1027cb`) | `gpt-6.2-sol` | Staged SSM `secrets/oidc_client_secret` as `.next`, included it in Compose recreate hashing and `0400` `.prev` rollback in `deploy/host/apply-release.sh` and `deploy/host/recovery.sh`, enforced `.env.failed`, `state/current`, and `state/rejected` guards under `promote.lock` (`KUROKEEP_AUTO_UPDATE=1` from `deploy/host/pull-update.sh`), and synced probes and docs. All 4 host probe suites, Compose, Helm/`kubeconform`, `13/13` PR checks, main green. Neon **Approve** (3 low non-blocking notes). |
| 16 | `https://github.com/greglum/kurokeep/pull/117` (`7135c885`) | `gpt-6.2-sol` | Rejected `dbname` query overrides case-insensitively in `deploy/host/recovery-copy.sh` and `deploy/host/recovery.sh` while preserving remaining query strings, lowered `deploy/host/backup.sh` cap from 8 GiB to S3's 5 GB (`5,000,000,000` bytes) limit and ordered uploads `artifacts.tar` first and `recovery-manifest.json` last, added offline `deploy/host/tests/backup-probe.sh` in `Makefile`, extended `recovery-reenable-probe.sh`, and updated `docs/OPERATIONS.md`. All 5 host probe suites, Compose, Helm/`kubeconform`, `13/13` PR checks. Neon **Approve** (2 low non-blocking notes). |

### Wave 17 (Active): Console Decide limits and 200-row endpoint cap notices

- **Branch**: `wave-17/console-decide-limits-and-cap-notices` (from `origin/main` `7135c885c0003bd7826303e4ae4fef2b739dd41a`)
- **Author model**: `gpt-6.2-sol`
- **Design check**: Reading `capabilities['model.decide'].max_input_chars` with a 32,000-character fallback and validating combined Unicode scalar length across `input` and `context` brings Workbench Decide into parity with `crates/resources/src/decide/mod.rs`; adding 200-row endpoint cap notices on Usage, Overview allowance warnings, PrincipalBudgets, and PromptPicker closes remaining silent-truncation gaps using existing Console styles.
- **Acceptance condition**:
  - `npm --prefix console run typecheck`, `npm --prefix console run lint`, `npm --prefix console run build` (`<= 1,024 KB`), `npm --prefix console test`, `make check-docs`, `make check-shell`, `bash scripts/check-invariants.sh origin/main`, `gitleaks git`, and all required PR CI checks exit 0.
- **Verification / Review / Merge**: Pending verification, PR creation, CI run, and Gemini 4 Neon review.
