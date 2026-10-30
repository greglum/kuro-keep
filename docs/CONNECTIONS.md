# Model provider connections

Part of the middleware contract (`ARCHITECTURE.md`, "Resources and accounting"). Code:
`crates/resources/src/connection/` (`secrets.rs` for credential scope), `admin_connections.rs`,
`egress.rs`, `model/` (`openai.rs`, `anthropic.rs`, `gemini.rs`, `gemini_embed.rs`, `cohere.rs`,
`sse.rs`, `auth.rs`); migrations `2001_connections.sql` and `2002_connection_protocols.sql`.

Resources are grouped by capability (`model.generate`, `model.embed`, `model.decide`); the vendor or host is a
detail of a connection. Three layers: a connection (protocol, endpoint, region, credential
reference, network policy), a resource that uses it (model name, dimensions, pricing, timeout),
and the unchanged grants.

## Operator routes

All are operator-only on the management origin, CSRF-checked like other admin writes, and
audited (`connection.create`, `connection.update`). The audit detail never carries `auth`; an
update records the changed field names and, when `base_url` changes, its old and new values.

| Route | Purpose |
| --- | --- |
| `GET /api/v1/admin/connections` | List (`limit`, `cursor`); secrets shown as `{ref, set}` |
| `POST /api/v1/admin/connections` | Create: `id`, `display_name`, `protocol`, `preset`, `base_url`, `region`, `api_version`, `auth`, `allow_private_network` (default false), `enabled` |
| `PATCH /api/v1/admin/connections/{id}` | Change `display_name`, `base_url`, `region`, `api_version`, `auth`, `allow_private_network`, `enabled`; omitted fields keep their values and an explicit `null` clears `base_url` (back to the preset default), `region` or `api_version`. An empty patch is `422`. Protocol and preset are fixed |

## Protocols and presets

Protocols: `openai_compatible`, `anthropic`, `gemini`, `cohere` and `bedrock` (a region;
credentials from the host role). Every protocol but `bedrock` needs a `base_url` that passes the
egress policy and takes no `region`; `api_version` applies to `openai_compatible` and
`anthropic` only. A connection that sends a credential (auth kind not `none`) needs an `https`
`base_url` whatever `allow_private_network` says, except to a loopback IP literal
(`127.0.0.0/8`, `::1`), where the key never crosses a network; checked on save and at admission. Each preset belongs to one protocol, and a preset on another protocol is
refused. The deterministic `http_fixture` is an inline test provider only, never a connection. `auth` is
`{kind: none | bearer | api_key_header, secret, header}` with `secret` a reference;
`api_key_header` takes a lowercase header name that is not a framing, hop-by-hop, proxy or
forwarding header (`host`, `content-*`, `transfer-encoding`, `connection`, `keep-alive`,
`proxy-*`, `authorization`, `cookie`, `te`, `trailer`, `upgrade`, `expect`, `http2-settings`,
`forwarded`, `x-forwarded-*`). Presets only supply defaults and checks. On `openai_compatible`:
`openai` (default base URL, bearer only, sends `dimensions` and `max_completion_tokens`),
`azure_openai` (`api-key` header by default, sends `dimensions` and `max_completion_tokens`,
`api_version` becomes the `api-version` query), `ollama` (default `http://127.0.0.1:11434/v1`,
so it needs `allow_private_network`; a keyed Ollama elsewhere needs https), `vllm`, `hf_tgi` (generate only) and `hf_tei` (embed
only). `vllm`, `ollama`, `hf_tgi` and no preset send `max_tokens`.

On the other protocols (adapters below):

| Preset | Protocol | Default `base_url` | Auth | Capabilities |
| --- | --- | --- | --- | --- |
| `anthropic` | `anthropic` | `https://api.anthropic.com` | `api_key_header`, `x-api-key` by default | generate |
| `gemini_api` | `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `api_key_header`, `x-goog-api-key` by default | generate, embed |
| `vertex_ai` | `gemini` | none: `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}` | `bearer` | generate, embed |
| `cohere` | `cohere` | `https://api.cohere.com` | `bearer` | generate, embed |

The `anthropic` protocol never serves `model.embed` (Anthropic has no embeddings API), with or
without a preset; `gemini` needs one of its two presets, since they differ in URL shape and
embed method. An `anthropic` connection, with or without the preset, stores `api_version`
`2023-06-01` when none is given; the adapter sends the stored value as `anthropic-version`. `vertex_ai` checks that `base_url` names a project and location
(`/v1/` or `/v1beta1/projects/{project}/locations/{location}`, lowercase ids).

Vertex AI credentials: Vertex takes a Google OAuth access token, which expires (normally after
an hour), and the middleware has no Google token exchange. The `bearer` secret is read like a
static key: it is read once per client, so a refreshed token takes effect only after a
connection edit or a restart. Put a token refreshed by something outside the middleware in the
connection's `file:` secret and edit the connection after each refresh, or prefer `gemini_api`
with an API key for unattended use. An expired token fails as a `401`, which is ambiguous like
any status.

Azure OpenAI has two URL shapes, and `azure_openai` checks them: a `base_url` containing
`/openai/deployments/{deployment}` needs a dated `api_version` (`YYYY-MM-DD` or
`YYYY-MM-DD-preview`), and a `base_url` ending in `/openai/v1` takes no `api_version`, `v1` or
`preview` (Microsoft Learn, "Azure OpenAI in Microsoft Foundry Models v1 API",
learn.microsoft.com/azure/foundry/openai/api-version-lifecycle, and the REST reference "Azure
OpenAI chat" for `/openai/v1`, checked 2026-10-29). On `/openai/v1` the `model` field is the
deployment name.

Why `max_completion_tokens`: OpenAI's chat completions reference deprecates `max_tokens` in its
favor and says `max_tokens` is not compatible with o-series (reasoning) models;
`max_completion_tokens` bounds visible and reasoning tokens together
(developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create,
checked 2026-10-29). The Azure v1 chat reference lists the same field and deprecation (checked
2026-10-29). Not verified: which dated Azure `api-version` values before the v1 API accept
`max_completion_tokens`; an old dated version may reject it.

## Credentials

A connection sends its credential to an operator-chosen host, so its reference is scoped away
from the host's other secrets. `secret` must be `env:MW_CONN_<NAME>` or `file:` a path inside
`connection_secrets_dir` (deployment config, default `/etc/middleware/connections`; keep it apart
from `/run/secrets`). Create and patch refuse any other reference, and a file that already
exists must be a regular file of at most 16 KiB with no symlink anywhere on its path below the
directory.

A file is opened relative to a handle on the canonical directory, one component at a time:
each subdirectory with `openat(O_NOFOLLOW | O_DIRECTORY)`, the file with
`openat(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)`. Each name is checked with a no-follow `fstatat`
before it is opened, so a device node or FIFO is never opened, and the open handle must be the
same device and inode that was checked. A subdirectory or file swapped for a symlink between
check and open is refused, not followed. The read is capped and runs off the async runtime. A
missing file or directory on the path is "not set yet": it is accepted on save and shows `set:
false`. Errors name the rule, never the reference. `set` in responses is computed under the same
rules, so it reveals nothing about references outside the scope.

Deployment rule: `connection_secrets_dir` and everything inside it must be owned by root and not
writable by the middleware user. Hard links inside the directory are the operator's
responsibility: a hard link is the file it names, so the middleware cannot tell one apart and
will read it.

Keys are static: a client reads its credential once, so a rotated key takes effect after any
connection edit or a restart. Every edit drops the cached clients of the model resources on that
connection, and a client whose build started before the edit is used for that request only and
never cached.

## Resources on a connection

A model resource sets either inline `provider` fields (the original form, still accepted) or
`connection`. Saving a revision checks that the connection exists and serves every capability
the resource declares, and that the resource sets `pricing` unless the connection is exempt.
Only a connection that actually reaches a private network without a credential is exempt (a
local Ollama, say): protocol `openai_compatible`, `allow_private_network`, auth kind `none`, and
a `base_url` host that is a private or loopback IP literal or resolves only to private or
loopback addresses (the ranges the egress policy allows only with `allow_private_network`). A
credential or a public address means the provider can charge, so the private flag on a public
endpoint does not exempt it. The lookup is bounded at 2 seconds and fails closed: a name that
does not resolve, or resolves to any public address, is not exempt. Bedrock connections refuse
`allow_private_network`, so they are never exempt. An inline `provider: bedrock` resource always
needs pricing; create and revise refuse one without it.

The exemption is checked three times. On save of a revision. On a connection patch that changes
`base_url`, `auth` or `allow_private_network`: if the result is not exempt, the patch is refused
while the current revision of any model resource using the connection has no pricing (a rename
or `enabled` change is not checked, so a connection can always be disabled). And at admission:
an unpriced call whose connection is not exempt now (its name started resolving to a public
address, say) is refused with `503 unavailable` and the message "This model resource has no
pricing and its connection is not a private, keyless one. An operator must set pricing." before
anything is reserved. An inline Bedrock revision stored before pricing was required still loads
and lists, and admission refuses its calls the same way. Saving a revision reads the connection
`FOR SHARE` and a connection patch holds it `FOR UPDATE`, so the two checks cannot race.

Admission reads the connection; a disabled one refuses with `503 unavailable` before anything is
reserved. A stored endpoint is checked against the egress policy, and a stored Bedrock region
(inline or on a connection) against the region rule, again at admission; a row written past the
API that fails either is `503 unavailable`. Any connection edit drops the cached clients of the
model resources on it, so the next request rebuilds them. A paid operation records its resource
revision, not the connection's state at the time; connection edits are in the audit log.

A call admitted under the exemption gets its own client whose resolver refuses any address that
is not private, so a name that starts answering with a public address between the admission
lookup and connect is refused at connect too (`egress::Reach`). Exempt and priced clients are
never shared: the bit is part of the cached client's wire.

## OpenAI-compatible adapter

The adapter posts `{base}/chat/completions` with `stream: true` and
`stream_options.include_usage`, maps `choices[0].delta.content` to deltas and the final chunk's
`usage` to usage, and treats a chunk with `error` or `"object": "error"`, or a finish reason
other than `stop`, `length`, `content_filter`, `tool_calls`, `function_call` or TGI's legacy
`eos_token` and `stop_sequence`, as a provider failure. Usage settles an operation only when the
stream ended with `[DONE]`; a stream without usage is never given synthetic usage, and a stream
that fails, times out, loses its client or ends without `[DONE]` is recorded `unresolved` even if
usage arrived. Embeddings post `{base}/embeddings`, place vectors by `index`, and require the
configured dimension and `usage.prompt_tokens`.

Response size caps: an embed body may be at most 64 KiB plus 32 bytes per input per dimension
(64 MiB ceiling); a generate stream at most 64 KiB plus 4 KiB per requested output token (16 MiB
ceiling). A response past its cap is ambiguous, like any failure after the request arrived.

Charge evidence: only a failure to connect (refused, DNS failure, egress refusal, TLS handshake)
or to build the request releases without charge; every status (4xx included), body failure and
timeout is ambiguous. Request and response bodies and provider error text are never logged.

## Anthropic, Gemini and Cohere adapters

Same rules as the OpenAI-compatible adapter: the shared SSE reader enforces the same stream and
embed caps, only a connect or build failure is `not_sent`, every status and mid-stream failure is
ambiguous, usage is never synthesized and settles only a stream that ended normally, and
bodies and provider error text are never logged.

- **Anthropic Messages** (`model/anthropic.rs`). `POST {base}/v1/messages` with `model`,
  `max_tokens`, `messages` (roles `user` and `assistant`), top-level `system` and `stream: true`.
  `message_start` gives `usage.input_tokens`; `content_block_delta` with a `text_delta` gives
  text; `message_delta` gives `stop_reason` and cumulative `usage.output_tokens` (an
  `input_tokens` there replaces the first); `message_stop` ends the stream. Input counts include
  `cache_creation_input_tokens` and `cache_read_input_tokens` when present (none are requested).
  Normal stop reasons: `end_turn`, `max_tokens`, `stop_sequence`, `tool_use`, `pause_turn`,
  `refusal` (billed, so it settles), `model_context_window_exceeded`; any other, or an `error`
  event, fails. `ping`, block start and stop, thinking deltas and unknown event types are
  ignored. Sources: docs.claude.com/en/api/messages, /en/docs/build-with-claude/streaming,
  /en/api/versioning and /en/api/errors (checked 2026-10-30).
- **Gemini** (`model/gemini.rs`, `model/gemini_embed.rs`). Generate posts
  `{base}/models/{model}:streamGenerateContent?alt=sse` (Gemini API) or
  `{base}/publishers/google/models/{model}:streamGenerateContent?alt=sse` (Vertex AI) with
  `contents` (roles `user` and `model`), `systemInstruction` and
  `generationConfig.maxOutputTokens`. The model name goes in the URL and must be letters,
  digits, `-`, `.`, `_` or `@`; any other is refused before sending. The stream has no end marker:
  a body that ends cleanly after a `finishReason` of `STOP`, `MAX_TOKENS`, `SAFETY`,
  `RECITATION`, `LANGUAGE`, `BLOCKLIST`, `PROHIBITED_CONTENT`, `SPII`, `IMAGE_SAFETY` or
  `CONTINUATION` ends normally; any other finish reason or an `error` chunk fails, and a body
  that ends without a finish reason is unresolved. Usage is the last `usageMetadata` with both
  `promptTokenCount` (plus `toolUsePromptTokenCount`) and `candidatesTokenCount` (plus
  `thoughtsTokenCount`, billed as output); after a finish reason, a missing
  `candidatesTokenCount` is 0 (a thinking model can spend the whole cap on thoughts). Parts marked `thought` are not streamed. Embeddings:
  the Gemini API posts one `{base}/models/{model}:batchEmbedContents` with one request per input
  (`model: models/{model}`, `content.parts[0].text`, `embedContentConfig.outputDimensionality`)
  and needs `embeddings[].values` in order and `usageMetadata.promptTokenCount`. Vertex AI posts
  `{base}/publishers/google/models/{model}:predict` once per input (`gemini-embedding-001` takes
  one input per request) with `parameters.outputDimensionality`, and sums
  `predictions[0].embeddings.statistics.token_count`. A failure after the first Vertex request
  was sent is ambiguous, since earlier inputs were charged. The embed purpose is the task type,
  `RETRIEVAL_DOCUMENT` or `RETRIEVAL_QUERY`: `embedContentConfig.taskType` (the request-level
  `taskType` is deprecated) or Vertex `instances[].task_type`. Sources:
  ai.google.dev/api/generate-content, ai.google.dev/api/embeddings, ai.google.dev/api
  (authentication), docs.cloud.google.com/gemini-enterprise-agent-platform/reference/models/text-embeddings-api
  and the Vertex `prediction_service.proto` HTTP bindings (checked 2026-10-30).
- **Cohere v2** (`model/cohere.rs`). `POST {base}/v2/chat` with `model`, `messages` (a first
  `system` message for the system prompt), `max_tokens` and `stream: true`. `content-delta`
  gives `delta.message.content.text`; `message-end` gives `delta.finish_reason` (normal:
  `COMPLETE`, `STOP_SEQUENCE`, `MAX_TOKENS`, `TOOL_CALL`; `ERROR`, `TIMEOUT` and others fail)
  and usage from `delta.usage.billed_units`, which is what Cohere charges (`tokens` counts more,
  including the prompt template). A stream that stops before `message-end` is unresolved.
  Embeddings post `{base}/v2/embed` with `texts`, `embedding_types: ["float"]`,
  `output_dimension` only for `embed-v{N}` models with N >= 4 (documented for `embed-v4` and
  newer; other models answer in their native size, still checked against `dimensions`) and
  `input_type` from the embed purpose: `search_document` or `search_query`. Usage is
  `meta.billed_units.input_tokens`. Sources:
  docs.cohere.com/reference/chat, /reference/chat-stream and /reference/embed (checked
  2026-10-30).

Embed purpose: corpus loading and app embed calls embed documents (an app may send `purpose:
"query"`); vector search embeds its query as a query. Cohere and Gemini send it as above; the
OpenAI-compatible protocol, Bedrock and the fixture ignore it. Decisions (`model.decide`) and
their structured-output fields are in [DECISIONS.md](DECISIONS.md).

Not verified against live services: whether Gemini's `batchEmbedContents` always fills
`usageMetadata.promptTokenCount` (documented; a response without it fails as ambiguous), the
shape of a Gemini or Cohere error sent mid-stream (an `error` field or event is treated as a
failure; anything else ends without `Done` and stays unresolved), and Vertex `:predict` for
embedding models other than `gemini-embedding-001`.

## Egress policy

Connection endpoints must use `https` unless `allow_private_network` is set. Link-local
(`169.254.0.0/16`, `fe80::/10`, which hold the metadata service), `fd00:ec2::254`, unspecified
(`0.0.0.0/8`, `::`), multicast, broadcast and reserved addresses are always refused, as are the
IPv6 transition and deprecated ranges 6to4 (`2002::/16`), Teredo (`2001::/32`), IPv4-compatible
(`::/96`), SIIT (`::ffff:0:0:0/96`), local-use NAT64 (`64:ff9b:1::/48`) and site-local
(`fec0::/10`). Private, loopback and shared ranges (`10/8`, `172.16/12`, `192.168/16`, `127/8`,
`100.64/10`, `::1`, `fc00::/7`) are refused unless `allow_private_network`. IPv4-mapped and
well-known NAT64 (`64:ff9b::/96`) addresses are checked
as IPv4. IP literals are checked when saved. Hostnames resolve through a resolver that checks
every address and refuses the whole answer if any fails; the connector connects only to the
checked addresses, so DNS rebinding cannot reach a refused one. Redirects, retries and
environment proxies are off. The inline `http_fixture` provider's endpoint passes the same checks
as a private network: local hosts are allowed, link-local and metadata addresses never are.

## Local testing

`fixtures openai --listen 127.0.0.1:9092` serves a credential-free OpenAI-compatible provider
at `http://127.0.0.1:9092/v1` (and `/openai/v1` for Azure-style paths). `fixtures vendors
--listen 127.0.0.1:9093` serves Anthropic (`/v1/messages`), Gemini (`/v1beta/models/...` and
Vertex-style `/v1/projects/{p}/locations/{l}/publishers/google/models/...`) and Cohere (`/v2/chat`,
`/v2/embed`) doubles on one port. Conformance tests: `crates/resources/tests/openai_conformance.rs`,
`anthropic_conformance.rs`, `gemini_conformance.rs`, `cohere_conformance.rs` and
`tests/connections.rs`.
