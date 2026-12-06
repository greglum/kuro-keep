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
8. **Wave 8 (Active): Allocation-free guardrail prefilter (`TextHints`)**
   - Add sound ASCII byte prefilters for built-in PII and prompt-injection regexes (`crates/resources/src/guardrails/patterns.rs`, `crates/resources/src/guardrails/engine/evaluate.rs`, `crates/resources/src/guardrails/runtime.rs`) with 3-run matched before/after microbenchmarks.
9. **Wave 9: Console and Workbench UX fixes**
   - Read Workbench `max_tokens` and `max_input_chars` from `capabilities['model.generate']`, show `held_cost_micros` on Usage, read 30-day totals from `breakdown.summary`, guard pending toggle clicks on Prompts and Guardrails, and add explicit cap notices on bounded admin views.
10. **Wave 10+: Fresh codebase discovery sweeps and Neon advisor reviews**
   - Continue fresh discovery and targeted PRs until 3 consecutive waves with Gemini 4 Neon find no improvement worth a PR.

## Decision Log

- **PR #74 handling**: Left PR #74 (`https://github.com/greglum/kurokeep/pull/74`) open because closing existing PRs is outside merge authority. Gemini 4 Neon reviewed `cc44fc5` against PR #74 (`0dcb8f9`) and advised treating PR #74 as superseded by merged PR #77 (`99d6da1` / `cc44fc5`) so Waves 4+ can proceed on `crates/resources/src/decide/mod.rs` and `crates/resources/src/guardrails/`. Verified in source/git history and adopted.
- **GitHub workflow scope**: The local `gh` OAuth token carries `'gist', 'read:org', 'repo'` scopes without `workflow`, so pushing `.github/workflows/nightly.yml` fails with `refusing to allow an OAuth App to create or update workflow`. Dropped `.github/workflows/nightly.yml` from Wave 1 because `scripts/e2e-local.sh` installs `console` dependencies automatically when missing or stale; optional `cache: npm` tuning in `.github/workflows/nightly.yml` is logged as an open item for a human with `gh auth refresh -h github.com -s workflow`.
- **Branching and review policy**: Every wave branches fresh from `origin/main` with one cohesive theme per PR, passes all local gates, receives a fresh independent Gemini 4 Neon review (where Neon did not author the commit), and merges into `main` only after required GitHub CI passes.

## Open Items Requiring Human Scope or Action

- Close superseded PR #74 (`https://github.com/greglum/kurokeep/pull/74`, superseded by merged PR #77 `99d6da1` / `cc44fc5`).
- Optional `.github/workflows/nightly.yml` speed-up (`cache: npm` in `setup-node` plus explicit `npm --prefix console ci`): requires `workflow` OAuth scope (`gh auth refresh -h github.com -s workflow`).

## Wave History

### Wave 1 (Completed): Close egress mutants, fix E2E console setup, and clear audit/rustdoc warnings

- **PR**: `https://github.com/greglum/kurokeep/pull/101` (merged `50bbfa05d18b53b02d18a2c57f154ae33276b2e3`, head `60ed25f`, author `claude-opus-5-5`).
- **Checks & Review**: `make check` (`501/501` Rust, `120/120` Console), `cargo doc -D warnings`, `make audit`, `make deny`, `make test-probes`, `make compose-config`, `make check-kubernetes`, `cargo mutants` (`75 caught, 5 unviable, 0 missed`), `13/13` PR checks, and post-merge `main` workflows (`47690633546`, `47690633568`, `47690633563`) all passed. `gemini-4-neon-high` **Approve**; both non-blocking nits fixed in `60ed25f`. Learned `gh` lacks `workflow` scope and PR #74 is superseded by PR #77.

### Wave 2 (Completed): Carry operator demotions and guardrail lockouts across DR principal UUID changes

- **PR**: `https://github.com/greglum/kurokeep/pull/102` (merged `c655e8a1eb34c954bf7fe47ac7a3b326b9cae9f2`, head `40bed6f45d26511071c1fda849875c532aad9816`, author `gpt-6.2-sol` + doc updates in `40bed6f`).
- **Design check**: Patching `deploy/host/revocations-read.sql` and `deploy/host/revocations-apply.sql` to carry `(issuer, subject)` with plain-UUID fallback for legacy snapshots is simpler than redesigning the snapshot format. Pre-2014/pre-2020 restored-copy compatibility comes from querying only `principals` and `apps` before checking `has_locks`.
- **Checks & Review**: `principal_disable_recovery` (`6/6`), `revocation_recovery` (`4/4`), `make check` (`502/502` Rust, `120/120` Console), `cargo doc -D warnings`, `make test-probes`, `make compose-config`, `make check-kubernetes`, `13/13` PR #102 checks, and post-merge `main` workflows (`47692508109`, `47692508139`, `47692508133` on `c655e8a1`) all passed. `gemini-4-neon-high` **Approve** (`0` blocking; applied `docs/RECOVERY.md` and `docs/improvement-log.md` notes, skipped legacy lock JSON test without `'i'`/`'s'` per test economy).

### Wave 3 (Completed): Audit `mcp_upstream.tools_sync` atomically inside `store::save`

- **PR**: `https://github.com/greglum/kurokeep/pull/103` (merged `874797887504a796c26b7faad23e85097c893ec6`, head `c3d2e2a`, author `gpt-6.2-sol`).
- **Design check**: Moving `audit::record` for `mcp_upstream.tools_sync` inside `store::save`'s transaction preserves error-path auditing and discovery flow without rewriting sync storage.
- **Checks & Review**: `mcp_discovery` (`5/5`), `mcp_upstreams` (`8/8`), `make check` (`503/503` Rust, `120/120` Console), `cargo doc -D warnings`, `check-invariants.sh`, and `13/13` PR #103 checks all passed. `gemini-4-neon-high` **Approve** (`0` blocking; skipped redundant unit DB re-query in `crates/resources/src/mcp_discovery/tests.rs` per test economy since integration suites cover committed pins and revision hints).

### Wave 4 (Completed): Apply output guardrails to `model.decide` responses

- **PR**: `https://github.com/greglum/kurokeep/pull/104` (merged `6f58641ea187896b9aac5d16db85de7f0a3fe8aa`, head `b96547d08ec83b0fdc486c1e51817a542e7b0a4b`, author `gpt-6.2-sol` + doc updates in `b96547d`).
- **Design check**: Passing `output_policies` and `principal_id` into `decide::run` and `own`, then reusing `evaluate_output_parts_with_policies` against `d.envelope()` and `contract::parse`, keeps billing settlement and schema validation unified without rewriting `decide`. Note: Wave 3 post-merge `main` workflows (`47694130961`, `47694130951`, `47694130946` on `8747978`) all passed before merge.
- **Checks & Review**: Local `make check` (`504/504` Rust, `120/120` Console), `cargo doc -D warnings`, `check-invariants.sh`, focused `model_retrieve_and_decide_guardrails` (`2/2`) + `decide` (`4/4`), and `13/13` PR #104 checks passed. `gemini-4-neon-high` **Approve** (`0` blocking; applied `docs/DECISIONS.md` global-and-app scope wording and `docs/improvement-log.md` test-scope wording; skipped duplicate `audit` integration row per test economy since `crates/resources/src/guardrails/structured_json.rs` unit-tests `audit`).

### Wave 5 (Completed): Shrink dev Rust build footprint and consolidate integration test binaries

- **PR**: `https://github.com/greglum/kurokeep/pull/105` (merged `985279e644fdc9c211f204bd2f3959d528d1b37a`, head `849ceee`, peer handoff `21a7725`).
- **Scope & Convention**: Added `Cargo.toml` dev profiles (`line-tables-only`, dependency `debug = false`, `[profile.dev-full]`), consolidated 63 integration binaries into 4 `tests/it/main.rs` suites (`access`, `releases`, `resources`, `server`), namespaced test DBs with `$CARGO_PKG_NAME` + `max_connections=300` in `scripts/test-rust.sh`, and updated `docs/ADAPTERS.md` and `docs/SQL.md`. Cuts dev build footprint from ~18-25 GiB to 2.7 GiB per worktree. Wave 6+ suites run via `--test it <filter>` and add submodules under `tests/it/main.rs`.
- **Checks & Review**: Local `make check` (`504/504` Rust across 16 suites, `120/120` Console), `cargo doc -D warnings`, `check-docs`, `check-shell`, `check-invariants.sh`, focused `model_retrieve_and_decide_guardrails` (`2/2`), `13/13` PR #105 checks, and Wave 4 post-merge `main` workflows on `6f58641` all passed. `gemini-4-neon-high` **Approve** (`0` blocking; updated comments in `849ceee`, kept `[profile.dev-full]` dependency `debug = false`).

### Wave 6 (Completed): Require positive `cache_write_micros_per_mtok` for prompt breakpoints

- **PR**: `https://github.com/greglum/kurokeep/pull/106` (merged `db4bb537e3d0739fe584efa94ff48179c3be0e9f`, head `76583e5`, author `gpt-6.2-sol`).
- **Design check**: Tightening `forwards_breakpoints` in `crates/resources/src/model/cache.rs` and save validation in `crates/resources/src/connection/mod.rs` (preserving `!priced` precedence over zero cache-write and keeping private keyless exemption) closed the zero-rate bypass without changing schema or client contracts.
- **Checks & Review**: Local `make check` (`505/505` Rust across 16 suites, `120/120` Console), `cargo doc -D warnings`, `check-docs`, `check-invariants.sh`, `cache_tests` (`5/5`), `connection_pricing` (`6/6`), `13/13` PR #106 checks, and Wave 5 post-merge `main` workflows on `985279e` all passed. `gemini-4-neon-high` **Approve** (`0` blocking; fixed `docs/MCP-AND-GATEWAY.md` colon and `crates/resources/src/gateway_dispatch.rs` doc comment in `76583e5`; kept `check_priced_users` unchanged because `pricing_exempt` applies only to `OpenaiCompatible` and `forwards_breakpoints` enforces `rate > 0` at runtime).

### Wave 7 (Completed): Harden `PolicyCache` generation checks, consolidate uncached callers, and batch guardrail hits

- **PR**: `https://github.com/greglum/kurokeep/pull/107` (merged `71fbf90bcd8e64f93f11a5838c3d553013163f2e`, head `493d9ee`, author `gpt-6.2-sol`).
- **Design check**: Propagating regressed generations before warm lookups in `PolicyCache::for_app_at`, coalescing lockout + generation into `check_lock_and_generation`, routing `embed` and MCP callers onto `PolicyCache` (removing dead pool-only helpers in `crates/resources/src/guardrails/prepared.rs`), and batching `guardrail_hits` via `UNNEST` removed duplicate DB queries and dead code cleanly.
- **Checks & Review**: Local `make check` (`506/506` Rust across 16 suites, `120/120` Console), `cargo doc -D warnings`, `check-docs`, `check-shell`, `test-probes`, `compose-config`, `check-kubernetes`, `check-invariants.sh`, `13/13` PR #107 checks, and Wave 6 post-merge `main` workflows on `db4bb53` all passed. `gemini-4-neon-high` **Approve** (`0` blocking; trimmed already-done `prepare_texts` note from Wave 8 backlog, kept `prepare_or_recheck_texts_cached` name to avoid churn).

### Wave 8 (Active): Skip built-in guardrail regexes with allocation-free `TextHints` prefilters

- **Branch**: `wave-8/guardrail-text-hints-prefilter` (from `origin/main` `71fbf90bcd8e64f93f11a5838c3d553013163f2e`)
- **Author model**: `claude-opus-5-5` (`4924ff4`, plus compile-time `concat!` on synthetic test keys for `gitleaks`)
- **Design check**: Scanning lazily on the first built-in rule in `evaluate_text_bounded` (invalidating `TextHints` on every redaction) and once per joined system prompt in `evaluate_cross_segment_system` avoids regex overhead on clean traffic without changing any matching rule semantics or allocation behavior.
- **Benchmark medians (3 matched runs of `make bench-micro ARGS="--iters 5000 --json"`)**:
  - `guardrails_text_clean`: p50 `41,708 -> 3,583 ns` (`11.64x`), mean `41,967.3 -> 3,649.5 ns` (`11.50x`).
  - `guardrails_text_redact`: p50 `28,750 -> 12,083 ns` (`2.38x`), mean `28,813.1 -> 12,383.2 ns` (`2.33x`).
  - `guardrails_tool_json`: p50 `19,583 -> 2,625 ns` (`7.46x`), mean `19,595.2 -> 2,633.4 ns` (`7.44x`).
  - `guardrails_compile_and_eval`: p50 `42,917 -> 7,000 ns` (`6.13x`), mean `43,074.6 -> 7,012.3 ns` (`6.14x`).
- **Acceptance condition**:
  - `KUROKEEP_REQUIRE_CHROME=1 ~/.local/bin/heavy-job -- make check` (Rust > 506 passed, 0 failed, 0 ignored; Console 120 passed, 0 failed), `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`, `make check-docs`, `gitleaks git`, and `bash scripts/check-invariants.sh origin/main` all exit 0.
- **Verification & Review**: PR `https://github.com/greglum/kurokeep/pull/108`; local `make check` (`509/509` Rust across 16 suites on pre-`concat!` code, re-verified `fmt-check`, `clippy`, `guardrails::patterns`, `120/120` Console unchanged), `cargo doc -D warnings`, `check-docs`, `check-invariants.sh`, and `gitleaks git` (`0` leaks) all exited 0. `gemini-4-neon-high` **Approve** (`0` blocking; fixed `gitleaks` synthetic key test literal with `concat!` and updated `docs/improvement-log.md` wording; kept eager `TextHints::scan(&joined)` in `evaluate_cross_segment_system` as sound and cheap).
