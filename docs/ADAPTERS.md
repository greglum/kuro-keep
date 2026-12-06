# Model protocol adapters

What each connection protocol sends and reads, its caps, and when a call is charged. Connections
themselves: [CONNECTIONS.md](CONNECTIONS.md). Addresses they may reach: [EGRESS.md](EGRESS.md).
Code: `crates/resources/src/model/` (`openai.rs`, `anthropic.rs`, `gemini.rs`, `gemini_embed.rs`,
`cohere.rs`, `bedrock.rs`, `sse.rs`, `auth.rs`).

## OpenAI-compatible adapter

The adapter posts `{base}/chat/completions` with `stream: true` and
`stream_options.include_usage`, maps `choices[0].delta.content` to deltas and the final chunk's
`usage` to usage, and treats a chunk with `error` or `"object": "error"`, or a finish reason
other than `stop`, `length`, `content_filter`, `tool_calls`, `function_call` or TGI's legacy
`eos_token` and `stop_sequence`, as a provider failure. Usage settles an operation only when the
stream ended with `[DONE]`, even if the client left before the end; a stream without usage is never
given synthetic usage, and a stream that fails, times out or ends without `[DONE]` is recorded
`unresolved` even if usage arrived. Embeddings post `{base}/embeddings`, place vectors by `index`, and require the
configured dimension and `usage.prompt_tokens`.

Response size caps: an embed body may be at most 64 KiB plus 32 bytes per input per dimension
(64 MiB ceiling); a generate stream at most 64 KiB plus 4 KiB per requested output token (16 MiB
ceiling). A response past its cap is ambiguous, like any failure after the request arrived.

Charge evidence: only a failure to connect (refused, DNS failure, egress refusal, TLS handshake)
or to build the request releases without charge; every status (4xx included), body failure and
timeout is ambiguous. Request and response bodies and provider error text are never logged.

## Anthropic, Gemini and Cohere adapters

Same caps, charge evidence and logging rules as the OpenAI-compatible adapter (the shared SSE
reader); usage settles only a stream that ended normally.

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
  that ends without a finish reason is unresolved. A blocked prompt has no candidates: a
  `promptFeedback.blockReason` of `SAFETY`, `BLOCKLIST`, `PROHIBITED_CONTENT` or `IMAGE_SAFETY`
  then ends normally as `content_filter`, and any other block reason is not a finish. Usage is the `usageMetadata` with both
  `promptTokenCount` (plus `toolUsePromptTokenCount`) and `candidatesTokenCount` (plus
  `thoughtsTokenCount`, billed as output) that reports the most output tokens: a later one replaces
an earlier one unless its output count is smaller; after a finish reason, a missing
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

## Amazon Bedrock adapter

`model/bedrock.rs` uses the AWS SDK `ConverseStream` for generation and `InvokeModel` (Titan Text
Embeddings V2) for embeddings, with SDK retries disabled, explicit connect (`min(5s, timeout)`),
read, and operation attempt timeouts. Credentials come from the AWS SDK's default
provider chain. Kurokeep documents two sources: the instance role, where the host can reach instance
metadata, and host-vended credentials that a `credential_process` profile reads from a file. The
production metadata guard blocks the instance role, so Bedrock there needs host-vended credentials.
Setup and rotation steps are in [EGRESS.md](EGRESS.md#host-vended-aws-credentials). Unit tests cover request
construction, stream event handling, embed parsing, and reading a replaced host credential file
through `credential_process`.

- **Generation (`ConverseStream`)**: Unrepresentable JSON numbers (non-finite or precision-lossy) in
  tool schemas or replayed tool arguments fail before dispatch (`not_sent`). Stream handling
  enforces `stream_cap` (64 KiB plus 4 KiB per requested output token, 16 MiB ceiling) across
  `ContentBlockStart` tool ID/name bytes, `ContentBlockDelta::Text` chunks, and
  `ContentBlockDelta::ToolUse` argument deltas; exceeding the cap fails as ambiguous.
  `MessageStop` validates `stop_reason` against `NORMAL_STOP` (`end_turn`, `tool_use`,
  `max_tokens`, `stop_sequence`, `guardrail_intervened`, `content_filtered`,
  `model_context_window_exceeded`); any other stop reason (such as `malformed_model_output` or
  `malformed_tool_use`) or EOF before `MessageStop` fails as ambiguous. `Metadata` after
  `MessageStop` supplies usage (`input_tokens + cache_read_input_tokens + cache_write_input_tokens`
  and `output_tokens`, keeping `cacheReadInputTokens` and `cacheWriteInputTokens` in native usage).
  When `ContentBlockStop` ends a tool call block that received no non-empty `ToolUse` argument
  delta, the adapter emits `"{}"` so zero-argument tool calls produce valid JSON object arguments.
- **Embeddings (`InvokeModel`)**: Sends one request per input (`{"inputText": ..., "dimensions": ...,
  "normalize": true}`). Only a pre-dispatch `not_sent` failure on the first input releases without
  charge; any failure after the first input is ambiguous. Each response body is capped at
  `embed_cap(1, dimensions)` (64 KiB plus 32 bytes per dimension, 64 MiB ceiling), parsed as
  `Vec<f32>`, verified for exact `dimensions` length and finite floats only (no `NaN` or
  infinity), checked for a non-negative `inputTextTokenCount`, and summed with checked arithmetic.

## Provider options and native values

The contract, the options each preset offers and the native fields each protocol returns are in
[CAPABILITIES.md](CAPABILITIES.md). What the vendor references say, behind those choices:

- **OpenAI-compatible** `reasoning_effort`: the Chat Completions reference lists `none` through
  `xhigh` and `max`, and says not every reasoning model supports every value;
  `max_completion_tokens` covers reasoning tokens. `max` is refused: Azure offers it only on the
  Responses API (GPT-6 and GPT-5.6), and `minimal` only on the original GPT-5 models. Verify
  provider-specific reasoning limits against the model catalog before enabling.
- **Anthropic** `thinking`: `{type: enabled}` is refused by Claude 4.7 and later and is the only
  form on Claude 4.5 models; thinking tokens count toward `max_tokens` and bill as output.
- **Gemini** `thinkingConfig`: `thinkingBudget` (largest documented range 32768, 2.5 Pro) is
  deprecated from Gemini 3 and refused by Gemini 4; `thinkingLevel` needs Gemini 3 or later;
  sending both is a documented error. The thinking guide says the output cap includes thought
  tokens; the `generateContent` reference and Vertex AI's thinking page do not. Whether Vertex AI's
  `FinishReason` enum matches the Gemini API's was not checked.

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

The `search.query` store adapters (Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus,
Pinecone, Redis), their wire shapes, sources and live checks: [SEARCH-STORES.md](SEARCH-STORES.md).

## Local testing

`fixtures openai --listen 127.0.0.1:9092` serves a credential-free OpenAI-compatible provider
at `http://127.0.0.1:9092/v1` (and `/openai/v1` for Azure-style paths). `fixtures vendors
--listen 127.0.0.1:9093` serves Anthropic (`/v1/messages`), Gemini (`/v1beta/models/...` and
Vertex-style `/v1/projects/{p}/locations/{l}/publishers/google/models/...`) and Cohere (`/v2/chat`,
`/v2/embed`) doubles on one port. `fixtures stores --listen 127.0.0.1:9094 --redis-listen 127.0.0.1:9095`
serves Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus and Pinecone search doubles over
HTTP and a Redis (RESP) double (`crates/resources/tests/it/search_conformance.rs`). Conformance tests: `crates/resources/tests/it/openai_conformance.rs`,
`anthropic_conformance.rs`, `gemini_conformance.rs`, `cohere_conformance.rs` and
`tests/it/connections.rs`. The inline `http_fixture` model provider needs `dev_fixture_providers = true`
in the server config (local hosts only); it is refused on save and at admission otherwise.
