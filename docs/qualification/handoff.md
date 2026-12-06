# Release qualification handoff

Use this page to hand a local release qualification to the next reviewer or
release owner. It records what was proved, where the proof lives, and what was
not covered. The first record below is the 2026-11-29 qualification.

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
