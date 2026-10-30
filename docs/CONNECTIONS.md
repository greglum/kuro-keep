# Model provider connections

Part of the middleware contract (`ARCHITECTURE.md`, "Resources and accounting"). Code:
`crates/resources/src/connection/` (`secrets.rs` for credential scope), `admin_connections.rs`,
`egress.rs`, `model/openai.rs`,
`model/sse.rs`; migration `2001_connections.sql`.

Resources are grouped by capability (`model.generate`, `model.embed`); the vendor or host is a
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

Protocols: `openai_compatible` and `bedrock` (a region; credentials from the host role). The
deterministic `http_fixture` is an inline test provider only, never a connection. `auth` is
`{kind: none | bearer | api_key_header, secret, header}` with `secret` a reference;
`api_key_header` takes a lowercase header name that is not a framing, hop-by-hop, proxy or
forwarding header (`host`, `content-*`, `transfer-encoding`, `connection`, `keep-alive`,
`proxy-*`, `authorization`, `cookie`, `te`, `trailer`, `upgrade`, `expect`, `http2-settings`,
`forwarded`, `x-forwarded-*`). Presets apply to `openai_compatible` and only supply defaults and
checks: `openai` (default base URL, bearer only, sends `dimensions` and `max_completion_tokens`),
`azure_openai` (`api-key` header by default, sends `dimensions` and `max_completion_tokens`,
`api_version` becomes the `api-version` query), `ollama` (default `http://127.0.0.1:11434/v1`,
so it needs `allow_private_network`), `vllm`, `hf_tgi` (generate only) and `hf_tei` (embed
only). `vllm`, `ollama`, `hf_tgi` and no preset send `max_tokens`.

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
exists must resolve inside that directory and be a regular file of at most 16 KiB. Its last
path component must not be a symlink: the file is opened with `O_NOFOLLOW | O_NONBLOCK` (so a
FIFO never blocks), the open handle must be the same device and inode that was checked, and the
read is capped and runs off the async runtime. A file that does not exist yet is accepted and shows `set:
false`. Errors name the rule, never the reference. `set` in responses is computed under the same
rules, so it reveals nothing about references outside the scope. Keys are static: a client reads
its credential once, so a rotated key takes effect after any connection edit or a restart: every
edit drops the cached clients of the model resources on that connection.

## Resources on a connection

A model resource sets either inline `provider` fields (the original form, still accepted) or
`connection`. Saving a revision checks that the connection exists and serves every capability
the resource declares, and that the resource sets `pricing` unless the connection is exempt.
Only a connection with `allow_private_network` and auth kind `none` (a local Ollama, say) is
exempt: a credential or a public endpoint means the provider can charge. Bedrock connections
refuse `allow_private_network`, so they are never exempt. A connection patch that ends the
exemption (going public or adding a credential) is refused while the current revision of any
model resource using it has no pricing. Saving a revision reads the connection `FOR SHARE` and a
connection patch holds it `FOR UPDATE`, so the two checks cannot race. Admission reads the
connection; a disabled one refuses with `503 unavailable` before anything is reserved. Any
connection edit drops the cached clients of the model resources on it, so the next request
rebuilds them. A paid operation records its resource revision, not the connection's state at
the time; connection edits are in the audit log.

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
at `http://127.0.0.1:9092/v1` (and `/openai/v1` for Azure-style paths). Conformance tests:
`crates/resources/tests/openai_conformance.rs` and `tests/connections.rs`.
