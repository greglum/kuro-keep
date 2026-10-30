# Model protocol adapters

What each connection protocol sends and reads, its caps, and when a call is charged. Connections
themselves: [CONNECTIONS.md](CONNECTIONS.md). Addresses they may reach: [EGRESS.md](EGRESS.md).
Code: `crates/resources/src/model/` (`openai.rs`, `anthropic.rs`, `gemini.rs`, `gemini_embed.rs`,
`cohere.rs`, `sse.rs`, `auth.rs`).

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

## Provider options and native values

The contract is in [CAPABILITIES.md](CAPABILITIES.md). What each adapter sends and reads:

- **OpenAI-compatible.** `provider_options.openai_compatible.reasoning_effort` goes out as the
  top-level `reasoning_effort` (presets `openai` and `azure_openai`). The Chat Completions reference
  lists `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max` and says not every reasoning
  model supports every value; `max_completion_tokens` covers reasoning tokens. The middleware
  accepts up to `xhigh` and refuses `max`, which Azure offers only on the Responses API. Azure's reasoning
  page lists the same values per model (`max` only on the Responses API for GPT-6 and GPT-5.6,
  `minimal` only on the original GPT-5 models). OpenAI's own per-model limits were not confirmed
  (its guide was not readable); the operator enables the option per model resource. Native: the
  finish reason, `usage.prompt_tokens_details.cached_tokens` and
  `usage.completion_tokens_details.reasoning_tokens` from the final usage chunk.
- **Anthropic.** `provider_options.anthropic.thinking` goes out as the top-level `thinking`:
  `{type: enabled, budget_tokens}` (at least 1024 and below `max_tokens`, checked at admission),
  `{type: adaptive}` or `{type: disabled}`. `enabled` is refused by Claude 4.7 and later and is the
  only form on Claude 4.5 models; thinking tokens count toward `max_tokens` and bill as output.
  `display`, `output_config` and the `between_tools` form are not offered. Thinking deltas are
  still never streamed. Native: `stop_reason`, `cache_creation_input_tokens`,
  `cache_read_input_tokens` and `output_tokens_details.thinking_tokens` (final `message_delta`).
- **Gemini.** `provider_options.gemini.thinkingConfig` goes out as
  `generationConfig.thinkingConfig`: `thinkingBudget` (-1 dynamic, 0 off, at most 32768, the
  largest documented range, 2.5 Pro) or `thinkingLevel` (`MINIMAL`, `LOW`, `MEDIUM`, `HIGH`), never
  both (a documented error). `thinkingBudget` is deprecated from Gemini 3 and refused by Gemini 4;
  `thinkingLevel` needs Gemini 3 or later. The thinking guide says the output cap includes thought
  tokens; the `generateContent` reference does not say so (an inference for that endpoint). Vertex
  AI's thinking page does not say it either, so on `vertex_ai` a `thinkingBudget` of -1 or at least
  `max_tokens` is refused (CAPABILITIES.md).
  `includeThoughts` is not offered. Native: `finishReason`, `cachedContentTokenCount`,
  `thoughtsTokenCount` and `toolUsePromptTokenCount`. Whether Vertex AI's `FinishReason` enum
  matches the Gemini API's was not checked.
- **Cohere** takes no provider options. Native: `finish_reason`, `usage.tokens.input_tokens`,
  `usage.tokens.output_tokens` and `usage.cached_tokens` from `message-end`.
- **Bedrock** takes no provider options. Native: `messageStop.stopReason`, and
  `cacheReadInputTokens` and `cacheWriteInputTokens` from the metadata event.

A finish reason that is not a plain token of 1-64 ASCII letters, digits or `_` is dropped, so a
self-hosted endpoint cannot put text into responses or the request record.

Sources (checked 2026-10-30): OpenAI Chat Completions create reference,
developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create (no
date shown); Azure OpenAI reasoning models,
learn.microsoft.com/en-us/azure/foundry/openai/how-to/reasoning (updated 2026-10-26); Anthropic
Messages reference and extended thinking, platform.claude.com/docs/en/api/messages and
/docs/en/build-with-claude/extended-thinking (no date shown); Gemini `generateContent` reference,
ai.google.dev/api/generate-content (updated 2026-10-26), Gemini thinking guide,
ai.google.dev/gemini-api/docs/thinking (updated 2026-10-14), Vertex AI thinking,
cloud.google.com/vertex-ai/generative-ai/docs/thinking (updated 2026-10-30); Cohere chat stream,
docs.cohere.com/reference/chat-stream (no date shown).

## Vector stores

`search.query` adapters (`crates/resources/src/search/`): the middleware embeds the query and the
store ranks. Each request carries the corpus's fixed filter, the app's typed filter and the
visibility filter inside the store's own search, as JSON data; each answer is read for the mapped
fields only. Contract and corpus mapping: [SEARCH.md](SEARCH.md). Every store failure (connect,
status, oversized or unreadable answer, a hit outside the visibility filter) is `502
upstream_failed` with a fixed logged cause; store error bodies are never read. Answers are capped at
64 KiB plus 256 KiB per requested hit (16 MiB at most). The deployment's `sql_timeout_ms` bounds
the read and the whole request (a total deadline, so a store that trickles its answer cannot hold
a search); connects take at most 5 seconds. A hit outside the visibility filter, the fixed filter
or the app's `document_id` terms fails the search ([SEARCH.md](SEARCH.md), "Visibility").

- **Qdrant** (`search/qdrant.rs`). `POST {base}/collections/{collection}/points/query` with
  `query` (the vector), `using` (named vector), `limit`, `filter.must` (conditions `match.value`,
  `match.any`, `range`), `with_payload.include` and `with_vector: false`. Answer:
  `result.points[]` with `score` and `payload`. Auth: `api-key` header or `Authorization: Bearer`.
  Sources: api.qdrant.tech/api-reference/search/query-points (fetched 2026-10-30), qdrant.tech
  documentation /concepts/filtering/ and /guides/security/ (fetched 2026-10-30).
- **OpenSearch k-NN** (`search/elastic.rs`). `POST {base}/{index}/_search` with `size`,
  `_source` (the mapped fields) and `query.knn.{field}: {vector, k, filter}`. The `filter` applies
  during the search on the `faiss` and `lucene` engines only (k must be 1-10,000). Answer:
  `hits.hits[]` with `_score` and `_source`. Auth: Basic or bearer. Sources:
  docs.opensearch.org/latest/query-dsl/specialized/k-nn/index/ and
  /vector-search/filter-search-knn/efficient-knn-filtering/ (fetched 2026-10-30).
- **Elasticsearch kNN** (`search/elastic.rs`). `POST {base}/{index}/_search` with top-level
  `knn: {field, query_vector, k, num_candidates, filter}`, `size` and `_source`. A filter inside the
  `knn` clause pre-filters (applied during the search); none is sent outside it.
  `num_candidates` is `10 * k`, at least `k` and at most 10,000. Answer as OpenSearch. Auth:
  `Authorization: ApiKey`, Basic or bearer. Sources:
  elastic.co/docs/solutions/search/vector/knn/filtered-knn-search and
  elastic.co/docs/api/doc/elasticsearch/authentication (fetched 2026-10-30).
- **Chroma** (`search/chroma.rs`, HTTP API v2).
  `POST {base}/api/v2/tenants/{tenant}/databases/{database}/collections/{collection_id}/query` with
  `query_embeddings: [vector]`, `n_results`, `include: [documents, metadatas, distances]` and
  `where` (`$eq`, `$in`, `$gt`, `$gte`, `$lt`, `$lte`; several wrapped in `$and`, visibility with
  grants as `$or`). Answer: column-major `ids`, `documents`, `metadatas`, `distances` (lower is
  closer). Auth: `x-chroma-token` or bearer. Sources:
  docs.trychroma.com/reference/chroma-api/record/query-collection and
  /docs/querying-collections/metadata-filtering (fetched 2026-10-30).

Live checks (2026-10-30, local Docker, one at a time, containers removed after): each request
shape the adapters send was replayed with curl against a three-document collection, with and
without a granted restricted id, and the answer shape the adapters read was confirmed.

| Store | Image | Result |
| --- | --- | --- |
| Qdrant | `qdrant/qdrant:v1.20.0` | PASS: filter, `match.any`, `range`, nested `should`, `api-key` (401 without it) |
| OpenSearch | `opensearchproject/opensearch:3.9.0` (lucene engine) | PASS: k-NN filter, nested `should` with `minimum_should_match`, Basic (401 without it) |
| Elasticsearch | `docker.elastic.co/elasticsearch/elasticsearch:9.5.5` | PASS: `knn.filter`, `ApiKey` (401 without it) |
| Chroma | `chromadb/chroma:1.5.9` | PASS: `where` with `$and`, `$or`, `$in`, `$gte`; a single clause without `$and`. Token auth NOT RUN (server auth not configured) |

Not verified live: the full middleware path against these images (the conformance suite runs it
against the fixture), OpenSearch on the `faiss` engine, Qdrant point ids other than integers,
number equality on Qdrant float payloads (Qdrant documents `match` for keyword, integer and bool),
and Chroma's maximum `n_results`.

## Local testing

`fixtures openai --listen 127.0.0.1:9092` serves a credential-free OpenAI-compatible provider
at `http://127.0.0.1:9092/v1` (and `/openai/v1` for Azure-style paths). `fixtures vendors
--listen 127.0.0.1:9093` serves Anthropic (`/v1/messages`), Gemini (`/v1beta/models/...` and
Vertex-style `/v1/projects/{p}/locations/{l}/publishers/google/models/...`) and Cohere (`/v2/chat`,
`/v2/embed`) doubles on one port. `fixtures stores --listen 127.0.0.1:9094` serves Qdrant,
OpenSearch, Elasticsearch and Chroma search doubles (`crates/resources/tests/search_conformance.rs`). Conformance tests: `crates/resources/tests/openai_conformance.rs`,
`anthropic_conformance.rs`, `gemini_conformance.rs`, `cohere_conformance.rs` and
`tests/connections.rs`. The inline `http_fixture` model provider needs `dev_fixture_providers = true`
in the server config (local hosts only); it is refused on save and at admission otherwise.
