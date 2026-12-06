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

1. **Wave 1 (Active): CI, egress mutation tests, supply chain, and rustdoc cleanliness**
   - Close all 4 surviving `kurokeep-egress` mutants (`crates/egress/src/lib.rs`, `crates/egress/src/tests.rs`), fix E2E Node/Console setup inside `scripts/e2e-local.sh` (runs `npm --prefix "$mw/console" ci --ignore-scripts --no-audit --no-fund` before Docker work) and `scripts/e2e/checks_releases.py` without modifying `.github/workflows/nightly.yml`, update yanked `pin-project-lite` (`Cargo.lock`), and fix all 6 rustdoc warnings.
2. **Wave 2: DR identity recovery for operator restrictions and lockouts**
   - Carry operator principal demotions (`principals.off`) and active guardrail lockouts across principal UUID changes via `(issuer, subject)` matching (`deploy/host/revocations-read.sql`, `deploy/host/revocations-apply.sql`, `crates/server/tests/principal_disable_recovery.rs`).
3. **Wave 3: Atomic `mcp_upstream.tools_sync` success audit**
   - Move `mcp_upstream.tools_sync` success audit inside `store::save`'s transaction (`crates/resources/src/mcp_discovery/store.rs`, `crates/resources/src/mcp_discovery/mod.rs`, `crates/resources/src/mcp_discovery/tests.rs`).
4. **Wave 4: `model.decide` output guardrails**
   - Apply output guardrails against `d.envelope()` before returning `model.decide` responses while keeping billing settlement and `422 validation_failed` (`field: guardrail`) behavior intact (`crates/resources/src/decide/mod.rs`, `docs/DECISIONS.md`).
5. **Wave 5: Prompt-cache positive `cache_write_micros_per_mtok` guard**
   - Require `cache_write_micros_per_mtok > 0` for `forwards_breakpoints` (`crates/resources/src/model/cache.rs`) and reject explicit `0` on paid model saves (`crates/resources/src/connection/mod.rs`, `docs/RESOURCES-AND-ACCOUNTING.md`, `docs/MCP-AND-GATEWAY.md`).
6. **Wave 6: `PolicyCache` generation hardening, consolidation, and batch hit recording**
   - Reject regressed DB generations in `PolicyCache::for_app_at` (`crates/resources/src/guardrails/cache.rs`), fold lockout and generation lookup into `check_lock_and_generation` (`crates/resources/src/guardrails/hits.rs`), consolidate `embed` and `/mcp` onto `PolicyCache`, delete dead pool-only helpers, and batch `guardrail_hits` inserts with `UNNEST`.
7. **Wave 7: Allocation-free guardrail prefilter (`TextHints`)**
   - Add sound ASCII byte prefilters for built-in PII and prompt-injection regexes (`crates/resources/src/guardrails/patterns.rs`, `crates/resources/src/guardrails/engine/evaluate.rs`, `crates/resources/src/guardrails/runtime.rs`) with before/after microbenchmarks and inline `prepare_texts` in `crates/resources/src/guardrails/prepared.rs`.
8. **Wave 8: Console and Workbench UX fixes**
   - Read Workbench `max_tokens` and `max_input_chars` from `capabilities['model.generate']`, show `held_cost_micros` on Usage, read 30-day totals from `breakdown.summary`, guard pending toggle clicks on Prompts and Guardrails, and add explicit cap notices on bounded admin views.
9. **Wave 9+: Fresh codebase discovery sweeps and Neon advisor reviews**
   - Continue fresh discovery and targeted PRs until 3 consecutive waves with Gemini 4 Neon find no improvement worth a PR.

## Decision Log

- **PR #74 handling**: Left PR #74 (`https://github.com/greglum/kurokeep/pull/74`) open because closing existing PRs is outside merge authority. Gemini 4 Neon reviewed `cc44fc5` against PR #74 (`0dcb8f9`) and advised treating PR #74 as superseded by merged PR #77 (`99d6da1` / `cc44fc5`) so Waves 4+ can proceed on `crates/resources/src/decide/mod.rs` and `crates/resources/src/guardrails/`. Verified in source/git history and adopted.
- **GitHub workflow scope**: The local `gh` OAuth token carries `'gist', 'read:org', 'repo'` scopes without `workflow`, so pushing `.github/workflows/nightly.yml` fails with `refusing to allow an OAuth App to create or update workflow`. Dropped `.github/workflows/nightly.yml` from Wave 1 because `scripts/e2e-local.sh` installs `console` dependencies automatically when missing or stale; optional `cache: npm` tuning in `.github/workflows/nightly.yml` is logged as an open item for a human with `gh auth refresh -h github.com -s workflow`.
- **Branching and review policy**: Every wave branches fresh from `origin/main` with one cohesive theme per PR, passes all local gates, receives a fresh independent Gemini 4 Neon review (where Neon did not author the commit), and merges into `main` only after required GitHub CI passes.

## Open Items Requiring Human Scope or Action

- Close superseded PR #74 (`https://github.com/greglum/kurokeep/pull/74`, superseded by merged PR #77 `99d6da1` / `cc44fc5`).
- Optional `.github/workflows/nightly.yml` speed-up (`cache: npm` in `setup-node` plus explicit `npm --prefix console ci`): requires `workflow` OAuth scope (`gh auth refresh -h github.com -s workflow`).

## Wave History

### Wave 1 (Active): Close egress mutants, fix E2E console setup, and clear audit/rustdoc warnings

- **PR**: `https://github.com/greglum/kurokeep/pull/101` (`wave-1/fix-ci-egress-mutants-audit-rustdoc` from `origin/main` `498586774061cc18843bccedeed0166de7618359`)
- **Author model**: `claude-opus-5-5` (plus parent progress log and non-blocking review fixes; `.github/workflows/nightly.yml` excluded due to token scope)
- **Acceptance condition**:
  - `cargo mutants --in-place --file crates/egress/src/lib.rs --package kurokeep-egress --cargo-arg=--locked --cargo-arg=--lib` exits 0 with 0 missed mutants.
  - `KUROKEEP_REQUIRE_CHROME=1 ~/.local/bin/heavy-job -- make check` exits 0 (`fmt-check`, `clippy`, `check-rustdoc`, `test-rust`, `test-console`, `check-docs`, `check-shell`).
  - `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked` exits 0 with 0 warnings.
  - `make audit`, `make deny`, `actionlint -shellcheck=shellcheck`, `make test-probes`, `make compose-config`, `make check-kubernetes`, and `bash scripts/check-invariants.sh origin/main` all exit 0.
- **Verification**:
  - Prior full tree (`f2dda16`): `make check` exit 0 (75 Rust suites: 501/501; Console 120/120), `make audit` exit 0, `make deny` exit 0, `make test-probes` exit 0, `make compose-config` exit 0, `make check-kubernetes` exit 0, `cargo mutants` exit 0 (80 tested: 75 caught, 5 unviable, 0 missed).
  - Updated review-fix head: `make fmt-check`, `make clippy`, `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`, `make test-rust ARGS="-p kurokeep-egress"`, `make check-docs`, and `bash scripts/check-invariants.sh origin/main` (re-verified before push to PR #101).
- **Review**: `gemini-4-neon-high` reviewed `55f7946` and returned **Approve** (0 blocking findings, 2 non-blocking doc/hint nits, both applied). GitHub PR #101 CI checks running before merge.
