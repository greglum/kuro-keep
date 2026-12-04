# Local latency budget

Declared before traffic measurement for the Kurokeep release qualification.
These are local acceptance limits for interactive traffic with a deterministic
model, one gateway instance and one PostgreSQL instance.

| Request class | p50 | p95 | p99 | Errors | Successful requests/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| OpenAI Chat Completions | 50 ms | 150 ms | 300 ms | 0 | at least 30 |
| Governed SQL region metrics | 40 ms | 100 ms | 200 ms | 0 | at least 40 |

Run both classes together at 24 outstanding requests, with 12 persistent HTTP
clients per class. This represents a small active team and puts pressure on the
default four-connection SQL resource pool. Each client sends its next request
after consuming the current response. Run a five-second warm-up and three
20-second samples. Every sample must pass independently. Report all attempts,
status and transport errors, successful throughput over elapsed wall time
including drain, and nearest-rank latency over successful requests from send
through full body. Validate that successful responses contain fixture output.
Use one scoped key for gateway calls and one authenticated app session for SQL.

## Run the benchmarks

Run `make bench-micro` for the CPU-only hot paths. Each case warms up before
10,000 measured iterations. Use `make bench-micro ARGS="--quick --json"` for
500 iterations and JSON, or `--iters N` to set the count. The table and each
entry in the JSON `benchmarks` array give p50, p95, p99 and mean in nanoseconds,
plus operations per second. Compare `guardrails_text_clean` with
`guardrails_compile_and_eval` for prepared and cold policy costs on the same
prompt. The tool JSON case scans clean historical tool arguments.

Start and seed the local fixture stack in `deploy/compose.local.yaml`, then run
`make bench-load ARGS="--bootstrap-local"` against that disposable stack. This
signs in through the fixture issuer as `operator-1`, sets up the local Workbench
grants and load allowance, and revokes the scoped chat key when the run ends.
For an already configured stack, run `make bench-load` with `BENCH_API_KEY`,
`BENCH_COOKIE` (the Workbench `Cookie` header value), and `BENCH_CSRF_TOKEN` in
the environment. Give the app enough tokens and at least 12 concurrent paid
reservations. Both modes use the seeded `fixture-model` and `facts-sql`.

The default URL is `http://127.0.0.1:8080`. Use `--url` to select a different
loopback port. Both modes use the stack's Console and Workbench host names.
Use `--quick` for a two-second warm-up and one five-second sample at the same
concurrency and limits. Use `--json` to get a summary with per-phase, per-class
results. Both formats report attempts, errors by type, wall time including
drain, successful requests per second, and p50, p95 and p99 over successful
responses. The command exits nonzero on a fixture, transport, or budget failure.
