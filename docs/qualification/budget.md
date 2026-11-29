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
