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

## Local testing

`fixtures openai --listen 127.0.0.1:9092` serves a credential-free OpenAI-compatible provider
at `http://127.0.0.1:9092/v1` (and `/openai/v1` for Azure-style paths). `fixtures vendors
--listen 127.0.0.1:9093` serves Anthropic (`/v1/messages`), Gemini (`/v1beta/models/...` and
Vertex-style `/v1/projects/{p}/locations/{l}/publishers/google/models/...`) and Cohere (`/v2/chat`,
`/v2/embed`) doubles on one port. Conformance tests: `crates/resources/tests/openai_conformance.rs`,
`anthropic_conformance.rs`, `gemini_conformance.rs`, `cohere_conformance.rs` and
`tests/connections.rs`. The inline `http_fixture` model provider needs `dev_fixture_providers = true`
in the server config (local hosts only); it is refused on save and at admission otherwise.
