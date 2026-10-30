# Decision models (`model.decide`)

A decision returns a typed result instead of free text: a label from a closed set, a score in
[0, 1], or JSON that matches a schema the operator stored with the resource. The middleware checks
the model's answer and refuses anything that does not match, so apps get the guarantee rather
than the model's best effort. Code: `crates/resources/src/decide/`. Routes:
[HTTP-ROUTES.md](HTTP-ROUTES.md). Connections and protocols: [CONNECTIONS.md](CONNECTIONS.md).

## Resource configuration

A model resource adds `decide` beside (or instead of) `generate` and `embed`:

```json
{
  "connection": "openai-org",
  "decide": {
    "model": "provider-model-name",
    "max_tokens": 256,
    "output": { "kind": "label", "labels": ["spam", "ham"] }
  },
  "pricing": { "input_micros_per_mtok": 150000, "output_micros_per_mtok": 600000 }
}
```

- `model`: the provider's model name, sent to the connection's generation endpoint. Any protocol
  that serves `model.generate` serves `model.decide` (Hugging Face TEI does not).
- `max_tokens` (optional, 1-32768): the answer's output cap. Default 512, always capped by the
  deployment's `model_max_output_tokens`.
- `output`, one of:
  - `{"kind": "label", "labels": [...]}`: 1-64 unique, non-empty labels of at most 64 characters.
  - `{"kind": "score"}`: a number from 0 to 1.
  - `{"kind": "json", "schema": {...}}`: a JSON Schema subset. Every node has one `type`
    (`object`, `array`, `string`, `number`, `integer`, `boolean`, `null`) and only these keywords:
    `properties`, `required` and `additionalProperties: false` for objects, `items` for arrays,
    `maxLength` for strings, `minimum` and `maximum` for numbers, `enum` (1-64 values of the node's
    type) and `description` (at most 500 characters). At most 16 KiB serialized, 8 levels deep and
    64 properties per object. Anything else is refused on save, so a stored schema never means
    more than the validator checks.

Saving the revision adds the `model.decide` capability. Grants work as for every operation: the
app and the user each need a `model.decide` grant on the resource; `model.generate` grants do not
cover it. Pricing follows the rule for every model resource.

## What the model is asked

The system instruction is fixed text plus the output contract; app text never goes into it. It
asks for JSON only: one object `{"result": <value>}`, no other keys, no code fences, no other
text, with `<value>` matching the contract's schema (shown in full). The user turn is the app's
`input`, preceded by `Context:` and the app's `context` when one is sent. The answer is parsed as
JSON (one surrounding Markdown code fence is tolerated) and checked against the envelope
`{"type": "object", "properties": {"result": <value schema>}, "required": ["result"],
"additionalProperties": false}`. The app receives `<value>` alone.

Native structured output, where the connection supports it, sends the envelope schema without
`maxLength` (neither OpenAI's nor Gemini's supported-keyword list includes it); `parse` still
enforces it against the full stored schema:

- **OpenAI-compatible** presets `openai`, `azure_openai`, `ollama` and `vllm` send
  `response_format: {"type": "json_schema", "json_schema": {"name": "decision", "schema": <envelope>,
  "strict": <bool>}}`. `strict` is true only when OpenAI's strict mode accepts the schema: every
  object has `additionalProperties: false` and lists every property in `required`, and every
  array declares `items`. Otherwise it is false, the provider treats the schema as guidance, and
  the middleware's check still decides. OpenAI's page lists `pattern` and `format` as the
  supported string keywords, so `maxLength` is dropped from the copy. Unconfirmed risk: the
  subset allows a standalone `{"type": "null"}` node, which OpenAI shows only inside a type
  union; a strict call with one may be refused (400, `unresolved`). A
  connection without a preset, `hf_tgi` and `hf_tei` send no `response_format`.
- **Gemini** (both presets) sends `generationConfig.responseMimeType: "application/json"` and
  `generationConfig.responseJsonSchema`. Its copy also keeps `enum` only on `string`, `number`
  and `integer` nodes, the types the structured output guide documents it for; the middleware
  enforces `enum` everywhere. Gemini's guide says `maxLength` is ignored by the server. The Gemini API reference now marks
  `responseJsonSchema` as superseded by `responseFormat`, while Vertex AI v1 documents
  `responseJsonSchema` without deprecation, so the adapter uses the field both accept.
- **Anthropic, Cohere, Bedrock** and the inline fixture: the prompt alone carries the contract.

A decision takes no provider options (its body is `{input, context?}`; any other key is
`422 unsupported_option`). Its response adds `finish_reason` (normalized) and `usage.native` (the
provider's finish reason and usage counts), as generate does ([CAPABILITIES.md](CAPABILITIES.md)).

Apps learn a decision's output kind from `GET /_mw/api/v1/app` (`decide_output`): `{kind}`, plus
`labels` for a label decision. The JSON schema and its descriptions are operator text and stay on
the management API.

Thinking models: a Gemini model that thinks by default spends thinking tokens from
`maxOutputTokens`. A decision on such a model with the default 512-token cap can finish with no
answer (`MAX_TOKENS`, settled as charged, `422 decision_invalid`). Set `decide.max_tokens` well
above the expected answer (for example 2048) on thinking models. A final usage chunk without
`candidatesTokenCount` counts it as 0, so such a call still settles.

Numbers in `enum` compare by value: an answer of `1.0` matches a member `1`.

## Billing and outcomes

The paid lifecycle is generate's: admission authorizes `model.decide`, reserves (the estimate
counts the system instruction and the resource's output cap), persists dispatch intent, then
settles with the provider's usage when the stream ends normally. Then:

| Answer | Ledger | Request outcome | App response |
| --- | --- | --- | --- |
| Matches the contract | `settled` | `ok` | `200 {request_id, result, usage}` |
| JSON that does not match, not JSON, or over 64 KiB | `settled` (the provider charged) | `decision_invalid` | `422 decision_invalid`, no model text |
| Ended normally without usage | `unresolved` (`no_usage`) | as above, by the answer | as above, `usage.state` is `unresolved` |
| Provider failure after sending, deadline | `unresolved` | `upstream_failed` | `502 upstream_failed` |
| Connect refused (proof nothing was sent) | `released_no_charge` | `upstream_failed` | `502 upstream_failed` |
| Shutdown | `unresolved` | `unavailable` | `503 unavailable` |

The answer is held only in memory to check it; prompts and answers are never logged or stored.
Error bodies carry the request id, and `GET /_mw/api/v1/requests/{id}` gives the billing state.

## Sources

- OpenAI Structured Outputs guide and Chat Completions reference (`response_format` with
  `json_schema`, strict-mode rules, "Supported schemas": string keywords `pattern` and `format`,
  `maxLength` listed only as unsupported for fine-tuned models), platform.openai.com/docs/guides/structured-outputs
  and /docs/api-reference/chat/create, checked 2026-10-30.
- Gemini structured output guide, "JSON schema support" (`enum` for strings and for numbers and
  integers; `minLength` and `maxLength` ignored), ai.google.dev/gemini-api/docs/structured-output
  (page dated 2026-10-21), checked 2026-10-30.
- Cohere Embed API v2, `output_dimension` "only available for `embed-v4` and newer models",
  docs.cohere.com/reference/embed, checked 2026-10-30.
- Gemini API `GenerationConfig` (`responseMimeType`, `responseJsonSchema` and its supported
  keywords), ai.google.dev/api/generate-content (page dated 2026-10-26), and the structured output
  guide, ai.google.dev/gemini-api/docs/structured-output (2026-10-21), checked 2026-10-30.
- Vertex AI v1beta1 `GenerationConfig` (`responseJsonSchema`), docs.cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1beta1/GenerationConfig
  (2025-10-16), and the Vertex AI v1 .NET `GenerationConfig.ResponseJsonSchema` reference
  (2026-08-08), checked 2026-10-30.
- Ollama OpenAI compatibility (`response_format` on `/v1/chat/completions`) and structured outputs,
  docs.ollama.com/api/openai-compatibility and /capabilities/structured-outputs, checked 2026-10-30.
- vLLM OpenAI-compatible server and structured outputs (`response_format` `json_schema`),
  docs.vllm.ai/en/stable/serving/online_serving/openai_compatible_server and
  /en/latest/features/structured_outputs, checked 2026-10-30.

Not verified against live services: Azure OpenAI's `json_schema` support by API version (it is
sent on the preset; a deployment that refuses it answers 400, which is ambiguous and
`unresolved`), Ollama's handling of `strict`, and how each provider treats an envelope that is not
strict-eligible.
