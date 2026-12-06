# Kurokeep resources and accounting

Part of [ARCHITECTURE.md](ARCHITECTURE.md).

Resource configuration is versioned (`resource_revisions`); a request records the revision it used.
Credentials are references (`env:NAME` or `file:/run/secrets/name`) resolved at client creation;
values never enter the DB, API responses, logs or audit. A `file:` reference names a regular file
of at most 16 KiB. Narrower scopes: connection credentials in [CONNECTIONS.md](CONNECTIONS.md),
"Credentials", and SQL or pgvector `database_url` in [SQL.md](SQL.md), "Configuration". Disabling
a resource blocks new admission and drops its pool/client; in-flight work keeps its deadline.

SQL: operator-defined named operations with typed parameters on PostgreSQL, MySQL or MariaDB,
or SQL Server, each under a read-only guard, a time limit and row and byte caps ([SQL.md](SQL.md)).

Vector: corpora belong to a vector resource, in pgvector or in a store reached through a search
connection. `search.query` searches either, and the original pgvector route keeps `vector.search`;
grants, visibility and the paid query embedding are in [SEARCH.md](SEARCH.md).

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
transaction that locks the app's `app_budgets` row, adds the app's settled tokens and cost for the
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
- App allowances apply to every caller in an app, and operators can add optional per-user
  monthly caps (`principal_budgets`, managed at `/api/v1/admin/budgets/{app}/principals`) to
  isolate one user inside the shared app budget. Virtual API keys also accept optional
  token-bucket per-minute request (`rpm_limit`) and token (`tpm_limit`) limits plus monthly spend
  ceilings. Unresolved holds still count against both the user and app allowances until an
  operator reconciles them.
- Model pricing supports optional `cache_read_micros_per_mtok`, `cache_write_micros_per_mtok`, and
  `reasoning_micros_per_mtok` overrides on top of base input/output rates. Reservations and
  unresolved holds price conservatively at the highest applicable input/output rate, while settled
  calls bill each provider-reported cache and reasoning subset at its configured rate.
  `POST /v1/messages` forwards `cache_control` breakpoints only to model resources with a
  positive `cache_write_micros_per_mtok`. It checks each failover target on its own. Saves for
  inline Bedrock and models with non-exempt connections reject an explicit `0` cache-write rate.
  Omitting the rate bills any cache writes at the input rate. Set the rate (Anthropic's 5 minute
  write price, 1.25x input) to turn prompt caching on. Every forwarded breakpoint uses the default 5 minute
  cache: a `ttl` of `"1h"` is sent as 5 minutes, since one cache-write rate cannot price
  Anthropic's dearer 1 hour writes.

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
replays output. Idempotency records are pruned only after their window plus the future skew, the
request timeout (a retry accepted just before expiry may still be waiting to reserve) and 5 s, by both
the server and the database clock.
After raising
`idempotency_window_secs`, keys of calls made before the change can outlive their records, so retrying
those calls can be charged twice. Dispatch intent is committed before the provider call; a client that
leaves before that releases with no charge, and after it, only a provider's proof of no request
releases without charge. Startup and shutdown mark every `reserved` or `dispatched` row `unresolved`. A request
dropped after its reservation committed but before its owner task started leaves a `reserved` row
no task will end; the hourly retention releases such rows as `released_no_charge` once older
than the request and model timeouts plus a minute, and logs a warning with their count. They
never became `unresolved`, so `unresolved_reason` stays null. A `reserved` row never
committed dispatch intent, so nothing was sent: the release is exact, and the row stops counting
against `max_concurrent` and the app's allowance. The owner
task that dispatched an operation may still settle it once with provider-reported usage after it
was marked `unresolved`. Otherwise only an audited operator reconciliation with a reason moves
`unresolved` to `settled` or `released_no_charge`. When settling with no cost entered, the server
uses the recorded resource revision's standard token rates or managed search price per query.
When neither applies, it uses the recorded estimate if available. Models with specialized cache
or reasoning rates require an explicit cost. Entering zero records a zero cost with the reported
token counts. A no-charge release releases the hold without token counts or a cost.

Document ingestion stores the document's chunks in its job before the provider call. Retention
clears that text, and marks the job `failed` with error code `expired`, when no retry can finish
it. All of these must hold: the idempotency record is gone (or there was no key), billing is
`settled`, `released_no_charge` or `unresolved`, and the job is older than the request and model
timeouts plus a minute. An `embedded` job that never reached the vector store is cleared once its
record is gone and it has been idle for the record margin above. A `dispatched` call
may still be running, so its job is kept at any age; the next restart marks it `unresolved`. A
`reserved` job is kept until retention releases its stale hold as above, and the same sweep can then
clear it: a released hold can no longer dispatch. Clearing a job changes no billing: an unresolved
operation stays `unresolved` until its late owner settles it or an operator reconciles it. A
provider success that arrives after clearing settles its usage only while the operation is still
`unresolved`; an operator's earlier decision stands. Late success or failure, the job keeps its
recorded error, the upload answers `503` with it, and no vectors or document are stored. An operator
reconciliation changes only the billing. The job row itself goes with its paid operation.
