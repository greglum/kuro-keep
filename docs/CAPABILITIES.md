# Model capabilities, provider options and native values

The contract each model resource offers apps, beyond the routes in [HTTP-ROUTES.md](HTTP-ROUTES.md).
Code: `crates/resources/src/capabilities/` (matrix, checks, provider options),
`crates/resources/src/body.rs` (body parsing with field pointers) and
`crates/resources/src/model/native.rs` (native values). Per-protocol wire details and sources:
[ADAPTERS.md](ADAPTERS.md), "Provider options and native values".

## Capability matrix

A model resource's matrix says which request options each operation accepts. It is derived from
the connection's protocol and preset and from the resource configuration (the model's own
capability flags), so it is per model and endpoint, not per vendor. Two views:

- Operators: `GET /api/v1/admin/resources/{id}/capabilities` answers
  `{id, revision, capabilities, available_provider_options}`. `capabilities` has one entry per
  operation the current revision serves; `available_provider_options` lists the options the
  connection's preset could enable, `{<name>: {namespace, schema}}`.
- Apps: each model resource in `GET /_mw/api/v1/app` carries `capabilities` with the entries for the
  operations this app and user are granted.

Not to be confused with the `capabilities` array on resource rows and revision answers
(`["model.generate", ...]`): that lists the operations a revision serves.

Entries (JSON Schema fragments in `options`; numbers come from the deployment's limits):

```json
{
  "model.generate": {
    "options": {
      "system": { "type": "string" },
      "messages": { "type": "array", "minItems": 1, "maxItems": 64 },
      "max_tokens": { "type": "integer", "minimum": 1, "maximum": 1024 },
      "provider_options": { "openai_compatible": { "reasoning_effort": { "type": "string", "enum": ["none", "minimal", "low", "medium", "high", "xhigh"] } } }
    },
    "max_input_chars": 32000,
    "native": { "finish_reason": true, "usage": ["prompt_tokens_details.cached_tokens", "completion_tokens_details.reasoning_tokens"] }
  },
  "model.embed": {
    "options": {
      "inputs": { "type": "array", "minItems": 1, "maxItems": 64 },
      "purpose": { "enum": ["document", "query"], "default": "document", "applied": false },
      "dimensions": { "const": 1536 }
    },
    "dimensions": 1536,
    "max_input_chars": 32000,
    "native": { "finish_reason": false, "usage": ["prompt_tokens", "total_tokens"] }
  },
  "model.decide": {
    "options": { "input": { "type": "string", "minLength": 1 }, "context": { "type": "string" } },
    "output": { "kind": "label", "labels": ["spam", "ham"] },
    "max_tokens": 512,
    "max_input_chars": 32000,
    "native": { "finish_reason": true, "usage": ["..."] }
  }
}
```

- `provider_options` holds only the options the resource enables. Empty means none.
- `purpose.applied` is true where the provider embeds queries and documents differently (Cohere,
  Gemini). Elsewhere `purpose` is accepted and has no effect on the vectors; vector search sends
  `query` on every embedder.
- `dimensions` is fixed by the resource. An embed request may send it only as the same number.
- `temperature`, `stop` and other sampling options are not in any matrix, so they are refused.
  Several current models refuse sampling options outright: Anthropic API version `2026-10-21`
  answers 400 to any `temperature`, `top_p` or `top_k`, even at the default, and earlier versions
  answer 400 to a non-default value on Claude 4.7 and later (platform.claude.com/docs/en/api/migration-2026-10-21,
  dated 2026-10-21, and /docs/en/about-claude/model-deprecations, checked 2026-10-30); OpenAI
  reasoning models take only the default.

## Refusals

Admission refuses any option outside the matrix with `422 unsupported_option`, `field` set to the
option's JSON pointer and a `fix`. Nothing is dropped. The checks run before anything is reserved
or sent:

1. Before admission, the body is parsed as the operation's body type, which refuses any key it
   does not declare. An unknown top-level key (`/temperature`), an unknown namespace
   (`/provider_options/cohere`) or an unknown option name
   (`/provider_options/openai_compatible/seed`) is `unsupported_option`, at any depth. A wrong
   type or a missing required field is `422 validation_failed` with the pointer
   (`/max_tokens`, `/messages/0/role`). A body with several problems gets one refusal.
2. After the connection is resolved and before the admission transaction opens: a namespace
   other than the resource's protocol (`/provider_options/anthropic` on an OpenAI-compatible
   resource), an option the resource does not enable or its preset does not offer, and an embed
   `dimensions` other than the resource's are `unsupported_option`. Ranges that depend on the
   request (`budget_tokens < max_tokens`) are `validation_failed` with the pointer. The
   transaction then refuses with `409 conflict` if the resource's revision or its connection
   changed since that check; nothing is reserved, and the call can be retried.

SQL bodies and the original vector search body keep `validation_failed` for unknown keys, with the
pointer where the parser knows it (`/params/<name>`, `/k`, `/corpus`, `/query`). `search.query`
refuses an unknown key, an undeclared filter field and an op the field does not take with
`unsupported_option` at its pointer (`/rerank`, `/filter/0/field`, `/filter/0/op`).

## Search resources

Vector resources carry one entry, `search.query`: its options, `tier`, `adapter` and the filter ops
per field type. `tier` is `vector` (the middleware embeds the query) or `managed` (Azure AI Search,
Bedrock Knowledge Bases, Vertex AI Search rank the query text); managed entries cap `k` at the lowest of
100, `limits.vector_max_matches` (20 by default) and the resource's `max_matches`, and, on Bedrock, the query at 20,000 characters. Each corpus lists its own filter fields. Contract:
[SEARCH.md](SEARCH.md); managed wire details: [SEARCH-MANAGED.md](SEARCH-MANAGED.md).

## Provider options on `model.generate`

`provider_options: {<namespace>: {<name>: value}}`, where the namespace is the connection's
protocol. Names and values are the provider's own and go to the provider unchanged. An option runs
only when:

- its preset offers it (table below), and
- the resource enables it by name in `generate.provider_options` (the capability flag), checked
  against the preset when the revision is saved. Support differs by model (Claude 4.7 and later
  refuse `thinking: {type: enabled}`; Gemini 3 and later deprecate `thinkingBudget`), so the
  operator enables an option per model resource.

```json
{ "connection": "openai-org", "generate": { "model": "gpt-5.5", "provider_options": ["reasoning_effort"] } }
```

| Namespace | Option | Presets | Values | Sent as |
| --- | --- | --- | --- | --- |
| `openai_compatible` | `reasoning_effort` | `openai`, `azure_openai` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` | top-level `reasoning_effort` |
| `anthropic` | `thinking` | any Anthropic connection | `{type: enabled, budget_tokens}` (at least 1024, below `max_tokens`), `{type: adaptive}`, `{type: disabled}`; no other keys | top-level `thinking` |
| `gemini` | `thinkingConfig` | any Gemini connection | `{thinkingBudget}` (-1 dynamic, 0 off, up to 32768; on `vertex_ai` 0 to `max_tokens - 1`) or `{thinkingLevel}` (`MINIMAL`, `LOW`, `MEDIUM`, `HIGH`), not both | `generationConfig.thinkingConfig` |

`{type: enabled}` needs `max_tokens` above 1024, so it needs `model_max_output_tokens` above the
default 1024 in the deployment config; `adaptive` has no such floor.

Not offered: OpenAI-compatible options on other presets (unverified on Ollama, vLLM and TGI), Gemini
`includeThoughts` (thought parts are never streamed, so it would spend the stream cap on bytes
nobody receives), Anthropic `display` and `output_config`, and anything on Cohere or Bedrock. A
value the model refuses (an effort the model lacks, an unsupported thinking form) is a provider 400:
ambiguous and `unresolved`, as for every status.

Vertex AI's thinking page (cloud.google.com/vertex-ai/generative-ai/docs/thinking, updated
2026-10-13, checked 2026-10-30) calls the budget a soft limit and says thought tokens are billed,
but does not say they count inside `maxOutputTokens`. Until that is confirmed, a `vertex_ai`
request whose `thinkingBudget` is -1 (dynamic, up to 8,192 tokens) or at least `max_tokens` is
`422 validation_failed` at `/provider_options/gemini/thinkingConfig/thinkingBudget`, so the output
cap the reservation counts also bounds thinking. `thinkingLevel` is not bounded this way.

Reservation estimates do not change: every option above spends tokens inside the request's output
cap (`max_completion_tokens`, `max_tokens`, `maxOutputTokens`), and the estimate already counts the
full cap. The provider options are part of the request's input hash, so the same key with different
options is `409 idempotency_conflict`; a body without them hashes as before.

## Native values

Responses keep the provider's own values beside the normalized ones. They come from a fixed list of
fields per protocol: a finish reason that is a plain token (1-64 ASCII letters, digits or `_`;
anything else is dropped) and integer usage counts. Never model text, error bodies or the provider's
usage object as sent.

- Generate SSE: the `usage` event adds `native: {finish_reason?, usage?}`; the `done` event adds
  `finish_reason` (normalized) and `native`, when the provider sent any.
- Decide: `usage.native` and a top-level `finish_reason` (normalized).
- Embed: `usage.native` (`usage` counts only; embeddings have no finish reason).
- The request record keeps `native_finish_reason` (migration `2004`).

Normalized finish reasons: `stop` (natural end or stop sequence), `length` (output cap or context
window), `content_filter` (safety, recitation, refusal), `tool_use`, `other`.

| Protocol | Native finish reason | Native usage counts (generate) |
| --- | --- | --- |
| OpenAI-compatible | `choices[0].finish_reason` | `prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens` |
| Anthropic | `stop_reason` | `cache_creation_input_tokens`, `cache_read_input_tokens`, `output_tokens_details.thinking_tokens` |
| Gemini | `finishReason` | `cachedContentTokenCount`, `thoughtsTokenCount`, `toolUsePromptTokenCount` |
| Cohere | `finish_reason` | `tokens.input_tokens`, `tokens.output_tokens`, `cached_tokens` |
| Bedrock | `stopReason` | `cacheReadInputTokens`, `cacheWriteInputTokens` |

Embed native usage: OpenAI-compatible `prompt_tokens`, `total_tokens`; Cohere
`billed_units.input_tokens`, `tokens.input_tokens`; Gemini API `promptTokenCount`; none on Vertex
AI or Bedrock.
