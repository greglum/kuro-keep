# Middleware resources and accounting

Part of [ARCHITECTURE.md](ARCHITECTURE.md).

Resource configuration is versioned (`resource_revisions`); a request records the revision it used.
Credentials are references (`env:NAME` or `file:/run/secrets/name`) resolved at client creation;
values never enter the DB, API responses, logs or audit. A `file:` reference must name a regular
file of at most 16 KiB (symlinks are followed, as secret mounts use them); devices, FIFOs and
directories are refused without being read. Connection credentials (model and store connections)
are narrower: `env:MW_CONN_*`, or a file inside `connection_secrets_dir` with no symlink anywhere
in its path. A SQL or pgvector resource's `database_url` follows the same file rules with a wider
scope: `env:MW_*`, or a file inside `/run/secrets` or `connection_secrets_dir`; any other
reference is refused on save (`422`) and when a pool is built (`503`). Disabling a resource blocks new admission
and drops its pool/client; in-flight work keeps its deadline.

SQL: operator-defined named operations with typed parameters (`text`, `int`, `bool`, `date`) bound
as parameters, on one of three engines (`engine`: `postgres`, the default, `mysql` for MySQL and
MariaDB, or `sqlserver`). Each runs under its own read-only guard and time limit (PostgreSQL and
MySQL: a `READ ONLY` transaction; SQL Server: an always-rolled-back transaction, a read-only
statement check at save, and a client-enforced deadline), under a resource login that can only
read approved views. Rows and bytes are capped; exceeding a cap truncates with `truncated: true`.
Database hosts on link-local or metadata addresses are refused. Operators browse a resource's
schema and dry-run operations from the console. Engines, guards, value mapping and the operator
routes: `SQL.md`.

Vector: corpora belong to a vector resource and record `embedding_model`, `model_version`,
`dimension`. The vectors live in pgvector (the resource's own schema, loaded offline) or in a
vector store reached through a search connection (Qdrant, OpenSearch, Elasticsearch, Chroma,
Weaviate, Milvus, Pinecone, Redis),
whose corpora the resource maps onto collections or indexes. `search.query` searches either
([SEARCH.md](SEARCH.md)); the original pgvector route keeps `vector.search`. Search needs the
operation's grants plus app and user corpus grants
(`/admin/corpus-grants`); restricted documents also need a user document grant. Search embeds
the query as an accounted `model.embed` on the corpus's embedding resource, which needs the app and
user `model.embed` grants there, or rejects a mismatched model, version or dimension with
`unsupported_capability` before anything is reserved. Visibility filters run in the SQL `WHERE`
before ranking on pgvector, and inside the store's query filter on a store. Search takes an
`Idempotency-Key` because its embedding is paid.

Models: `generate` (SSE), `embed` and `decide` ([DECISIONS.md](DECISIONS.md)). Provider SDK retries are disabled. SSE events: `start`
(`request_id`, `model`, `release`, `resource_revision`), `delta` (`text`), `usage`
(`input_tokens`, `output_tokens`, `cost_micros`, `state`), then exactly one `done` or `error`
(`code`); a client that stopped reading (`slow_client`) gets neither, and the stream closes. `model_timeout_secs` must be below `request_timeout_secs`: embed and search wait for the
provider inside the request timeout, while a generate stream is bounded by the model deadline.

Connections: a model resource either names a connection (`/api/v1/admin/connections`, which
holds the protocol, endpoint, region, credential reference and network policy) or keeps inline
`provider` fields (the inline `http_fixture` test provider only with `dev_fixture_providers`).
Routes and presets are in `CONNECTIONS.md`, protocol adapters in `ADAPTERS.md`, and the egress
policy (connections and SQL databases) in `EGRESS.md`.

Paid operation lifecycle (all in PostgreSQL, one owner task per request):
`reserved -> dispatched -> settled | released_no_charge | unresolved`. Reservation is a
transaction that locks the app's budget-period row, adds the app's settled tokens and cost for the
period (a running total, `paid_app_period_totals`, one row per app and period) to the holds of
its reserved, dispatched and unresolved rows, and inserts only if the estimate fits. When
`limits.model_monthly_cost_micros` is set, the same transaction also takes one deployment-wide
lock and refuses a call whose cost hold would take every app's cost obligations for the month
past it (`allowance_exhausted`); it is off by default. The ceiling sums the period's running
totals (one row per app) plus the cost holds of every reserved, dispatched and unresolved row.
Both checks read the totals and the holds in one statement, so their cost stays flat as the month
fills. The ledger adds a row's tokens and cost to its app's total in the same statement that makes
the row `settled` (an owner's settle or an operator's reconciliation); a settled row never changes
again.

The estimate is the output cap plus an estimate of the input shaped like a BPE pre-tokenizer:
each run of ASCII letters at four bytes a token, each run of digits at three, spaces after the
first in a run at four (a single space between words is free), and every other ASCII byte and
every UTF-8 byte of non-ASCII text at one token each. Chat requests add 4 tokens per message and
3 for the reply (OpenAI cookbook, "How to count tokens with tiktoken", section 6). Decide counts
the request as sent: the wrapped user message, the system instruction and the response schema.

The estimate is not a bound. Byte-level BPE never yields more tokens than the text has bytes
([tiktoken](https://github.com/openai/tiktoken), "What is BPE anyway?"), so the one-token
classes are bounds, but a letter run can split finer than four letters a token. Adversarial
ASCII input can bill about 4 times the input estimate, and at most 5 times by the byte bound
(four letters and a free space are estimated as one token). Non-ASCII input is never
undercounted. What an app pays is the settled, provider-reported usage, so the gap matters in
only two places:

- A call that ends `unresolved` holds the most it can still be billed, replacing the estimate.
  With no reported usage (deadline, provider error, shutdown, a provider that sends none) that
  is the request's byte bound: input UTF-8 bytes plus the same overheads, plus the output cap.
  After partial usage, which may not be final, each component keeps the larger of the
  reported value and its request bound. A smaller partial report never lowers either bound. Rows marked `unresolved` by startup recovery, or by shutdown after their owner task
  stopped, keep the estimate.
- Between reservation and settlement, up to `max_concurrent` open calls can each settle above
  their hold.

Known limits, by design for now:

- Settled usage is never capped at the hold. Calls admitted near the end of an allowance can
  together take the period past `token_limit` or `cost_limit_micros` by up to `max_concurrent`
  times the difference between a call's settled usage and its hold (at most four fifths of
  `model_max_input_chars` input tokens each, by the byte bound). The next reservation sees the
  overrun and refuses. The deployment ceiling has the same overrun, bounded by
  `model_max_concurrency + model_queue_depth` reserved calls (20 by default): each one reserves
  while it holds a queue permit, before it waits for a run slot.
- Allowances are per app, not per user. One user of an app can use the whole allowance, and
  unresolved holds count until an operator reconciles them, so one user's unresolved calls can
  block every user of that app for the period.

When a generate client disconnects or stops reading, the owner stops sending but keeps reading
the provider until it ends or the model deadline passes, and settles with the provider's
end-of-stream usage; the request outcome still records `client_disconnect` or `slow_client`.
A vector search or SQL query whose handler is dropped before it answers also records
`client_disconnect` at any point after its request row commits: during the reservation, the
query embedding or the ranking. Managed search hands the row to its owner task: a caller gone
before dispatch records `client_disconnect`, and after dispatch the owner records the provider's
outcome (`ok` or the error code) whether or not anyone is waiting. That drop is usually the
client leaving; the request timeout cuts the same way, though the model and SQL timeouts sit below
it. The embedding's ledger entry still settles on its own. Startup closes any row a hard stop left
`started` as `process_restart`.
The `Idempotency-Key` header is
`v1.<unix_seconds>.<random>`; the record holds a hash of the key, scoped to app and principal, and a
request hash over key, operation, input hash, resource and resource revision. Keys older than
`idempotency_window_secs` or more than `idempotency_future_skew_secs` (default 60 s) in the future
are `key_expired`. A duplicate returns `200 {"duplicate": true, "request_id", "billing_state"}`
for the original (`409 idempotency_conflict` if the hash differs), never dispatches and never
replays output. Idempotency records are pruned only after their window plus the future skew and a
margin. Dispatch intent is committed before the provider call; a client that leaves before that
releases with no charge, and after it, only a provider's proof of no request releases without
charge. Startup and shutdown mark every `reserved` or `dispatched` row `unresolved`. A request
dropped after its reservation committed but before its owner task started leaves a `reserved` row
no task will end; the hourly retention releases such rows as `released_no_charge` once older
than the request and model timeouts plus a minute, and logs a warning with their count. They
never became `unresolved`, so `unresolved_reason` stays null. A `reserved` row never
committed dispatch intent, so nothing was sent: the release is exact, and the row stops counting
against `max_concurrent` and the app's allowance. The owner
task that dispatched an operation may still settle it once with provider-reported usage after it
was marked `unresolved`. Otherwise only an operator reconciliation (with a reason, audited) moves
`unresolved` to `settled` (cost derived from the recorded revision's pricing when omitted) or
`released_no_charge`.

