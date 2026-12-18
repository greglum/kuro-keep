# Release qualification handoff

Use this page to hand a local release qualification to the next reviewer or
release owner. It records what was proved, where the proof lives, and what was
not covered. Records appear newest first: `2026-12-18` (`v0.5.0`), `2026-12-07`, then `2026-11-29`.

## How to use this page

Each record separates two kinds of proof:

- **Source**: commits in this repository. Anyone with the repository can check
  them.
- **Evidence**: run logs, receipts, and harness scripts kept outside the
  repository in a dated evidence directory. They are not tracked here. Ask the
  release owner for a copy before relying on a number.

For a new qualification, copy the record layout below. Pin every revision by
full SHA. Declare the budget in source before measuring. Keep failed runs as
evidence and say why they failed. List every limitation that a reader might
assume was covered.

## Record: 2026-12-18 (`v0.5.0`)

### Pinned revisions (source)

| Role | Commit |
| --- | --- |
| Qualified `main` and `v0.5.0` tag (PR #195) | 852522f38b7c6340df76778e45ab7f07f16777ef |
| Comparison baseline (previous qualified `main`) | 9bc30155ca35ce3792f965595ae912c4f449d24b |

### Repository, E2E, and quickstart gates (evidence)

| Gate on `852522f3` | Result | Run |
| --- | --- | --- |
| CI on `main`, including four of the five offline host probes, Compose and Helm checks, and `cargo audit` | success | `50260110594` |
| CodeQL | success | `50260110532` |
| Nightly: full Compose E2E with axe-core (13 PASS, 0 failed, 0 skipped), `cargo deny`, Trivy, MSRV, egress mutants, coverage | success | `50260152285` |
| `scripts/quickstart-proof.sh` in CI on images built from this commit | 9 of 9 checks, then 8 of 8 after a second `up` (failover skipped) | `50260110594` |

`make check` was not run locally. The CI jobs above ran its parts. CI does not run `backup-probe.sh`, so it was run locally on the same `deploy/` files: 3 of 3 cases passed.

### Load benchmark (evidence)

`scripts/bench-load.sh --bootstrap-local` on `deploy/compose.local.yaml`, with images built from the commit named. Limits were not changed.

**First run, failed.** Started on a shared Mac at a one-minute load average of 65. No request errors.

| Image | Sample | Chat p50 ms | Chat p95 ms | Chat req/s | Chat | SQL |
| --- | --- | ---: | ---: | ---: | --- | --- |
| `852522f3` | sample-1 | 53.45 | 70.79 | 217.46 | FAIL (p50 limit 50 ms) | PASS |
| `852522f3` | sample-2 | 56.53 | 81.23 | 210.71 | FAIL (p50 limit 50 ms) | PASS |
| `852522f3` | sample-3 | 30.34 | 38.60 | 390.22 | PASS | PASS |

**Second run, passed.** One exclusive queue job alternated the two images, at a load average of 10 to 14. Desktop apps outside the queue still used about two cores when it started. All 24 samples passed with no request errors.

| Order | Image | Chat p50 ms | Chat p99 ms | Chat req/s | SQL req/s |
| --- | --- | --- | --- | --- | --- |
| 1 | `9bc30155` | 31.04, 27.45, 26.58 | 176.80, 87.47, 43.12 | 302, 409, 444 | 920, 1262, 1360 |
| 2 | `852522f3` | 28.10, 27.95, 26.69 | 43.58, 103.09, 91.10 | 402, 366, 388 | 1224, 1121, 1184 |
| 3 | `852522f3` | 26.51, 25.34, 27.42 | 39.78, 35.81, 80.18 | 448, 471, 409 | 1360, 1433, 1247 |
| 4 | `9bc30155` | 27.63, 27.38, 26.23 | 40.77, 40.57, 37.59 | 429, 434, 453 | 1313, 1321, 1384 |

Chat throughput for `9bc30155` and `852522f3` was 412 and 414 req/s by mean, and 431 and 406 req/s by median. Both images pass the limits with room to spare, so the first failure came from load on the machine. The samples vary too much to rule out a slowdown of around 5 to 15 percent. The `9bc30155` image itself ran at 617 to 748 req/s on 2026-12-07, so absolute figures from the two dates are not comparable.

### Published images (evidence)

Release workflow `50326568379` published three packages from tag `v0.5.0`, and all three answer an anonymous registry request. It signed and attested the two container images, not the Helm chart. `gh attestation verify` confirmed that both images were built from this repository at the tag commit. The Cosign signatures were not checked separately.

| Item | Digest |
| --- | --- |
| `ghcr.io/greglum/kurokeep:0.5.0` | sha256:f17a7dde89523249c48afb3307b19b027cbd7b05ea467de26501b2cd4b19f6b7 |
| `ghcr.io/greglum/kurokeep-fixtures:0.5.0` | sha256:be0486c374a1bff9e04c555cdcd9d10c626689f8f356befec7e4e2e8ef0b4212 |
| `ghcr.io/greglum/charts/kurokeep:0.5.0` | sha256:4abec6c1d897ed33c00c34258d709571f8792286e98fdcf001d9f77662c175ff |

**Recorded visitor run (2026-12-18 16:10 UTC, Apple Silicon, Colima, `linux/arm64`).** A fresh clone of the tag in an empty directory, a Docker configuration with no registry login, and neither Kurokeep image present locally:

```
git clone --branch v0.5.0 --depth 1 https://github.com/greglum/kuro-keep.git
docker compose -f deploy/compose.quickstart.yaml up -d                        # exit 0, pulled, nothing built
scripts/quickstart-proof.sh --expect-image ghcr.io/greglum/kurokeep:0.5.0     # 9 of 9 PASS
docker compose -f deploy/compose.quickstart.yaml up -d                        # exit 0, second run
scripts/quickstart-proof.sh --expect-image ghcr.io/greglum/kurokeep:0.5.0 --skip-failover   # 8 of 8 PASS
docker compose -f deploy/compose.quickstart.yaml down -v                      # exit 0
```

The stack was ready 18 seconds after `up` started. That includes pulling both Kurokeep images, but the PostgreSQL image (about 155 MB compressed) and the Debian base layer were already on the machine. The image revision label equals the tag commit. The same clone command, `up` and 9 of 9 checks also passed on a clean GitHub-hosted `linux/amd64` runner with no login and no cached quickstart images (`.github/workflows/published-quickstart.yml`, runs `50336858457` and `50338477322`). It was ready 26 and 24 seconds after `up` started, every download included, and its scoped-key check also covered `/v1/responses` and `/v1/messages`. A trimmed transcript is in the pull request that added this record.

### Independent reviews (evidence)

- Release: `claude-fable-5-2` checked the finished release and asked for the `linux/amd64` run above and clearer first-run steps in the README.
- PR #195: `gemini-4-neon` requested changes at `ed062ebd`. The fixes were re-reviewed by `gemini-4-neon` at `006c0b33`, whose tree is identical to the merge commit: **Approve**.

### Limitations and open human items

- One gateway instance and one PostgreSQL instance, with synthetic fixtures. Cloud KMS/SSM, ACME TLS, real model providers and multi-region latency are not covered.
- The load benchmark used images built locally from the commit, not the published ones.
- The published Helm chart is unsigned and was linted and rendered, not installed in a cluster.
- The quickstart was run in headless Chromium on macOS and Linux. Safari, Firefox and Windows were not tested.
- `release.yml` publishes the Helm chart before the final image tags. If the tag step fails, rerun the job so the chart does not point at a missing image.
- PR #74 is still open, superseded by merged PR #77, for a human to close.

## Record: 2026-12-07

### Pinned revisions (source)

| Role | Commit |
| --- | --- |
| Wave 35 baseline (PR #136) | 5c1137f8ef71187e30e20317aeea7e90fa4d0506 |
| Wave 36 merged PR #137 | c1f196995c8e38f11e1af3162c54a61c89ecd2ee |
| Wave 37 merged PR #138 | 75864c0e9a8cc24c51644d161e133ce9e36bec4b |
| Wave 38 / Qualified `origin/main` (PR #139) | 9bc30155ca35ce3792f965595ae912c4f449d24b |
| Sibling `kurokeep-ops` companion (`main`) | 34c182dee9f386f1532885dc080492c5d3900209 |

### Pinned runtime identities (evidence)

| Item | Identity |
| --- | --- |
| Gateway image (`kurokeep-local:dev`) | sha256:48d03245272be4676a7017fcd82c7895905565e86ab73c03866829b3f9c504aa |
| Fixture image (`kurokeep-fixtures:dev`) | sha256:8899f440b528dfc3bb17207658ec33c1a961f1ba84d12b893c3fe1592f1722b6 |
| PostgreSQL image | pgvector/pgvector:0.8.7-pg17@sha256:ac08538c6f8b9904c33c8224c5e5706dbe760aca29db1d096972b4052c22a75d |
| Post-merge `main` workflows (`9bc30155`) | CI `47794050677`, CodeQL `47794050642`, OpenSSF Scorecard `47794050727` (all success) |

### Repository, E2E, and infrastructure gates (evidence)

- **Workspace gate (`9bc30155`)**: `make check`, `make audit`, and `make deny` exited 0 (Rust tests across 19 access lib, 14 access it, 32 kernel lib, 8 egress, 50 releases lib, 34 releases it, 210 resources lib, 80 resources it, 23 server lib, 102 server it; 141/141 Console tests; 44 migrations checked by `scripts/check-invariants.sh`; 201 doc refs checked by `scripts/check-docs.sh`; ShellCheck; 0 RustSec advisories across 338 dependencies; cargo deny ok).
- **Live Compose E2E (`scripts/e2e-local.sh` with Playwright and axe-core)**: 13 PASS, 0 failures, 0 skipped across checks a, b, d, e, f1, f2, g, f3, h, h2, i, j, and k on `9bc30155`.
- **Host probes, Kubernetes/Helm, and Compose**: `make test-probes` passed all 5 suites (apply-release 11/11, pull-update 18/18, recovery-reenable 10/10, recovery-fetch 8/8, backup 3/3). `make check-kubernetes` passed `helm lint`, replicaCount=1 enforcement, preview-ingress and bedrock-credentials renders, and 5 `kubeconform` strict schemas (11, 10, 8, 11, and 10 valid resources). `make compose-config` validated `deploy/compose.yaml`, `deploy/compose.local.yaml`, and `deploy/compose.quickstart.yaml`.

### Load benchmark results on `9bc30155` (evidence)

Ran `scripts/bench-load.sh --bootstrap-local` against a fresh `deploy/compose.local.yaml` stack (37 GiB free on the artifact filesystem):

| Sample | Class | Attempts | Errors | p50 ms | p95 ms | p99 ms | Req/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| sample-1 | chat | 12,516 | 0 | 18.95 | 24.45 | 31.24 | 625.47 |
| sample-1 | sql | 38,938 | 0 | 5.97 | 7.98 | 11.27 | 1945.86 |
| sample-2 | chat | 12,347 | 0 | 19.21 | 24.42 | 29.78 | 617.02 |
| sample-2 | sql | 38,460 | 0 | 6.07 | 7.92 | 10.64 | 1921.99 |
| sample-3 | chat | 14,956 | 0 | 15.20 | 22.18 | 27.09 | 747.54 |
| sample-3 | sql | 45,524 | 0 | 5.00 | 7.19 | 9.69 | 2275.42 |

All smoke, warm-up, and sample phases passed within configured latency and throughput budgets with 0 errors.

### Sibling companion CLI and desktop app (evidence)

- Verified the sibling companion repo (`34c182dee9f386f1532885dc080492c5d3900209`) with fmt, clippy, 27/27 workspace unit and integration tests, cargo-deny, and exact byte-for-byte pinning against `docs/openapi-operator.json` across all 21 operator endpoints plus `/readyz`.
- Live end-to-end run against `http://console.localhost:8080` (`deploy/compose.local.yaml` on `9bc30155`): bootstrapped `operator-1`, minted a scoped token (`admin.read`, `metrics.scrape`, `admin.ops`), verified loopback-pinned connection and proxy bypass for plain HTTP, ran doctor, overview, requests list, routes list, apps list, and Prometheus metrics scrape (containing `kurokeep_requests_total`), launched the PGO desktop app against the live profile (`frame1_presented_ms=343.53`), ran remote plus local logout, and verified HTTP 401 on `/api/v1/me` with the revoked token.
- macOS PGO desktop bundle (5.9 MiB arm64 binary) passed 5-sample isolated launch timing under the 300 ms median budget: cold launch 1 = 425.96 ms, warm median (runs 2..5) = 191.06 ms, overall 5-run median = 195.13 ms. Launch hygiene passed arm64, unwind size (84,924 bytes), initializer count (3), minos (15.0), chained fixups, and 0 non-system dylibs; linked system framework count is 15 versus the 14-dylib default limit because macOS Keychain and native root certificate verification require Security framework linkage.

### Independent reviews (evidence)

- **Wave 36**: `gemini-4-neon-high` requested changes on Block squawk annotation and Focus/probe reset; fixed on PR #137 (`c1f19699`), all checks passed.
- **Wave 37**: `codex` (`gpt-6.2-astra`) requested changes on mint transaction locking, UI snippet flags, pagination, and lock test determinism; re-reviewed and approved `d05d882` (merged in PR #138).
- **Wave 38**: `gemini-4-neon-high` found 9 issues (including squawk annotations and sort-comparator locking); all fixed in `a139d9b`, re-reviewed, and approved prior to PR #139.
- **Companion app**: `codex` (`gpt-6.2-astra`) approved `56de141`; `cursor` (`grok-4.7`) flagged connect-time DNS resolution on `*.localhost`, fixed in `34c182de` with connect-time loopback resolution and proxy bypass and confirmed **Approve** by `claude-third` (`claude-sonnet-5-5`).

### Limitations and open human items

- Qualification runs covered one gateway instance and one PostgreSQL instance on Apple Silicon Colima with synthetic deterministic fixtures; production cloud KMS/SSM, ACME TLS, and multi-region latency are not tested here.
- Pre-existing PR #74 remains open (`CONFLICTING`, superseded by merged PR #77) for a human to close.
- Optional nightly workflow cache tuning requires GitHub `workflow` OAuth scope if updated later.

## Record: 2026-11-29

### Pinned revisions (source)

| Role | Commit |
| --- | --- |
| Fetched `origin/main` | 055850a85b275b4dabf510d7c8a822f3f14a9855 |
| Published quality wave (start) | d17ed9c19d96bee0502559023b25b6b1511a5984 |
| Qualified source | e70953223b3f6608ae3acf968adc4311325de424 |

`origin/main` is an ancestor of d17ed9c, and d17ed9c is an ancestor of
e709532. The qualified commit makes two changes. It sets `TCP_NODELAY` on
sockets accepted by the local fixtures in `crates/fixtures/src/serve.rs`, and it
declares the qualification latency budget (now enforced in `scripts/bench-load.sh`). The fixture change does not
compile into production routes. The gateway binary and the host script were the
same across the baseline and final runs.

### Pinned runtime identities (evidence)

| Item | Identity |
| --- | --- |
| Gateway (middleware) image, baseline and final | sha256:cccb9a3616b02676774aed92231929b42be77ec02d08e4a547932b5a413a4f84 |
| Model fixture image, baseline | sha256:8a6ea67995af60b6309ed0604d636e52696a694303038482af73b08bf7049b86 |
| Model fixture image, final | sha256:c643afb8d1afe73102cadeb73b4be25220f7fc779996453bd72e7f1bebecc419 |
| PostgreSQL image | pgvector/pgvector:0.8.7-pg17@sha256:ac08538c6f8b9904c33c8224c5e5706dbe760aca29db1d096972b4052c22a75d |
| Gate receipt | e709532, exit 0 |

Both runs used the same gateway image. The model fixture changed, and the
final run used a new disposable database and a host-backed artifact mount.

### Latency budget and results (evidence)

The qualification latency budget (declared at `e709532`, now enforced in `scripts/bench-load.sh`) was fixed before measurement. It
covers a closed loop of 24 outstanding requests: 12 keep-alive clients for
OpenAI Chat Completions and 12 for governed SQL region metrics, run together.
Each run has a smoke phase, a five-second warm-up, and three 20-second samples.
Every sample must pass on its own.

Images were built with the repository Dockerfile through
`deploy/compose.local.yaml`. The run-time Compose files and load scripts are
evidence, not source. The stack had a local OIDC issuer, one scoped fixture key, a synthetic SQL reader on
PostgreSQL, and one deterministic HTTP model. No paid provider was configured.
Accounting recorded simulated usage. The SQL pool (four connections) and model
slots (four) used repository defaults. The fixture app allowance was raised to
16 concurrent reservations so the requested load was not rejected.

Baseline at d17ed9c failed. SQL passed, but gateway p50 was about 125 ms
against the 50 ms limit in every sample. The qualified commit sets
`TCP_NODELAY` so the fixture flushes its small stream chunks without waiting for
TCP acknowledgements. The source fix is in the fixture only.

Final results at e709532:

| Sample | Class | Requests | Errors | p50 ms | p95 ms | p99 ms | Successful requests/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| sample-1 | gateway | 16,343 | 0 | 14.48 | 17.92 | 23.05 | 816.63 |
| sample-1 | sql | 51,228 | 0 | 4.55 | 5.87 | 7.93 | 2560.60 |
| sample-2 | gateway | 14,979 | 0 | 15.64 | 20.43 | 25.58 | 748.61 |
| sample-2 | sql | 47,319 | 0 | 4.91 | 6.63 | 8.81 | 2365.43 |
| sample-3 | gateway | 16,426 | 0 | 14.36 | 17.97 | 22.85 | 820.96 |
| sample-3 | sql | 51,207 | 0 | 4.55 | 5.92 | 7.90 | 2559.97 |

All three samples passed. The model fixture recorded 51,996 dispatches, which
matches successful gateway calls across smoke, warm-up, and samples. The final
runner checked the exact expected gateway answer and the seeded SQL region,
dates, visits, signups, and forecast flags. The baseline runner checked less: any
nonempty fixture content and three north rows.

One earlier post-change run is kept as a failure. Its artifact volume had about
1.9 GiB free, below the default 2 GiB floor, so later samples returned HTTP 503
`storage_pressure`. That is the expected fail-closed response. No setting or
budget was changed. The final run recreated the disposable stack with the
artifact directory on a host mount with ample space.

### Failed promotion and rollback (evidence)

The production host apply script ran against a throwaway root and Compose
project. Two same-schema images were pulled by digest from a loopback registry.
They used the release runtime and production Compose template, with isolated
ports, short health intervals, and a fixture Caddy configuration.

The bad image shipped an invalid middleware command. Config preflight passed,
Compose started the candidate, and health failed after the swap. The host script
restored the starting digest automatically, and Docker reported it healthy.
HTTPS readiness returned 200 again. The check confirmed the running image ID
matched the starting digest, and verified `.env`, the current symlink,
`state/current`, and the failed `state/history` entry.

A repeat drill sampled readiness during the swap: HTTP 200 before and after, and
no response during the interruption. The host shell probes (`make test-probes`)
passed all ten cases.

### Repository gate (evidence)

`make check` ran on e709532 through the shared heavy-job queue and exited 0.
An earlier run reached the final ShellCheck stage, but its outer shell lost the
exit status. Both logs are kept.

### Independent review (evidence)

A separate reviewer checked e709532 against d17ed9c. They accepted the
fixture-only TCP change and asked for the stricter gateway and SQL validation,
which the final run used. They confirmed each sample met the budget, the
dispatch totals agreed, the storage-pressure run was kept as a failure, and the
rollback restored the image, health, readiness, state, and failure history. The
repository gate was still running during that review and has its own receipt.

### Limitations

- Latency covers one gateway and one PostgreSQL instance on one Apple Silicon
  Mac under Colima, with a deterministic model and synthetic SQL data. It says
  nothing about real provider latency, public-network latency, or multi-instance
  deployments.
- The rollback drill covers a same-schema promotion on a local host. Production
  DNS, AWS SSM, ECR, ACME, and the schema-change restore path were not exercised.
- The TLS certificate and `X-MW-Release` header were local fixtures, so the
  drill makes no claim about public infrastructure.
- The evidence lives outside the repository. This page summarizes it but does
  not replace the raw logs.
