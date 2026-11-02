# Model provider connections

Part of the middleware contract (`ARCHITECTURE.md`, "Resources and accounting"). Code:
`crates/resources/src/connection/` (`secrets.rs` for credential scope), `admin_connections.rs`,
`egress.rs`, `model/` (`openai.rs`, `anthropic.rs`, `gemini.rs`, `gemini_embed.rs`, `cohere.rs`,
`sse.rs`, `auth.rs`); migrations `2001_connections.sql` and `2002_connection_protocols.sql` (2005 to 2007 redefine its
protocol check for search).

Resources are grouped by capability (`model.generate`, `model.embed`, `model.decide`); the vendor or host is a
detail of a connection. Three layers: a connection (protocol, endpoint, region, credential
reference, network policy), a resource that uses it (model name, dimensions, pricing, timeout),
and the unchanged grants.

Split by topic: this file (routes, protocols, presets, credentials, resources on a connection);
[ADAPTERS.md](ADAPTERS.md) (what each protocol adapter sends, reads and charges, and local
fixtures); [EGRESS.md](EGRESS.md) (which addresses connections and SQL databases may reach).

## Operator routes

All are operator-only on the management origin, CSRF-checked like other admin writes, and
audited (`connection.create`, `connection.update`). The audit detail never carries `auth`; an
update records the changed field names and, when `base_url` changes, its old and new values.

| Route                                  | Purpose                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `GET /api/v1/admin/connections`        | List (`limit`, `cursor`); secrets shown as `{ref, set}`                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `POST /api/v1/admin/connections`       | Create: `id`, `display_name`, `protocol`, `preset`, `base_url`, `region`, `api_version`, `auth`, `allow_private_network` (default false), `enabled`                                                                                                                                                                                                                                                                                                                      |
| `PATCH /api/v1/admin/connections/{id}` | Change `display_name`, `base_url`, `region`, `api_version`, `auth`, `allow_private_network`, `enabled`; omitted fields keep their values and an explicit `null` clears `base_url` (back to the preset default), `region` or `api_version`; a null `api_version` on `anthropic` or `azure_ai_search` restores that protocol's default version. An empty patch is `422`. Protocol and preset are fixed. A patch of only `display_name` and `enabled` skips the settings checks, so a row saved under older rules can still be renamed or disabled; admission still refuses it |

## Protocols and presets

Protocols: `openai_compatible`, `anthropic`, `gemini`, `cohere` and `bedrock` (a region;
credentials from the host role), the search stores `qdrant`, `opensearch`, `elasticsearch`,
`chroma`, `weaviate`, `milvus`, `pinecone` and `redis`, and the managed retrieval services
`azure_ai_search`, `bedrock_kb` and `vertex_ai_search` (below). `bedrock` takes a `region` and no
`base_url`. `bedrock_kb` needs a `region` and takes an optional `base_url`. Every other protocol
needs a `base_url` that passes the egress policy ([EGRESS.md](EGRESS.md)) and takes no `region`.
`api_version` applies to `openai_compatible`, `anthropic` and `azure_ai_search` only. A connection
that sends a credential (auth kind not `none`) needs an `https` `base_url` whatever
`allow_private_network` says, except to a loopback IP literal (`127.0.0.0/8`, `::1`), where the
key never crosses a network; checked on save and at admission. Each preset belongs to one
protocol, and a preset on another protocol is refused. The deterministic `http_fixture` is an
inline test provider only, never a connection. `auth` is
`{kind: none | bearer | api_key_header | basic | api_key, secret, header}` with `secret` a
reference (`basic` and `api_key` are for search stores, below). `api_key_header` takes a lowercase
header name that is not one of these framing, hop-by-hop, proxy, routing or credential headers:
`host`, `content-length`, `content-type`, `content-encoding`, `accept-encoding`,
`transfer-encoding`, `connection`, `keep-alive`, `proxy-connection`, `proxy-authorization`,
`proxy-authenticate`, `authorization`, `cookie`, `te`, `trailer`, `upgrade`, `expect`,
`http2-settings`, `forwarded`, `x-forwarded-for`, `x-forwarded-host` and `x-forwarded-proto`. Presets only supply defaults and checks. On `openai_compatible`:
`openai` (default base URL, bearer only, sends `dimensions` and `max_completion_tokens`),
`azure_openai` (`api-key` header by default, sends `dimensions` and `max_completion_tokens`,
`api_version` becomes the `api-version` query), `ollama` (default `http://127.0.0.1:11434/v1`,
so it needs `allow_private_network`; a keyed Ollama elsewhere needs https), `vllm`, `hf_tgi` (generate only) and `hf_tei` (embed
only). `vllm`, `ollama`, `hf_tgi` and no preset send `max_tokens`.

On the other protocols (adapters: [ADAPTERS.md](ADAPTERS.md)):

| Preset       | Protocol    | Default `base_url`                                                                              | Auth                                          | Capabilities    |
| ------------ | ----------- | ----------------------------------------------------------------------------------------------- | --------------------------------------------- | --------------- |
| `anthropic`  | `anthropic` | `https://api.anthropic.com`                                                                     | `api_key_header`, `x-api-key` by default      | generate        |
| `gemini_api` | `gemini`    | `https://generativelanguage.googleapis.com/v1beta`                                              | `api_key_header`, `x-goog-api-key` by default | generate, embed |
| `vertex_ai`  | `gemini`    | none: `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}` | `bearer`                                      | generate, embed |
| `cohere`     | `cohere`    | `https://api.cohere.com`                                                                        | `bearer`                                      | generate, embed |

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

## Search connections

A search connection serves `search.query` to vector resources and no model capability; a model
resource on one is refused on save, and a vector resource needs one. Each store protocol has a
preset of the same name. Store endpoints are operator-provided; Bedrock Knowledge Bases derives
its default endpoint from the required region:

| Preset             | Auth kinds                                       | Default header   |
| ------------------ | ------------------------------------------------ | ---------------- |
| `qdrant`           | `none`, `api_key_header`, `bearer`               | `api-key`        |
| `opensearch`       | `none`, `basic`, `bearer`                        |                  |
| `elasticsearch`    | `api_key`, `basic`, `bearer`, `none`             |                  |
| `chroma`           | `none`, `api_key_header`, `bearer`               | `x-chroma-token` |
| `weaviate`         | `none`, `bearer`                                 |                  |
| `milvus`           | `none`, `bearer` (`user:password` or an API key) |                  |
| `pinecone`         | `api_key_header`                                 | `api-key`        |
| `redis`            | `none`, `basic`                                  |                  |
| `azure_ai_search`  | `api_key_header`, `bearer`                       | `api-key`        |
| `bedrock_kb`       | host role SigV4 (`none` in connection config)    |                  |
| `vertex_ai_search` | `bearer`                                         |                  |

Two auth kinds exist for these stores only. `basic` sends `Authorization: Basic` with the base64 of
the referenced secret, which holds `user:password` (on `redis`, the same secret is sent as `AUTH
user password`; use `default` as the user for a plain `requirepass`); `api_key` sends
`Authorization: ApiKey` with the referenced secret, Elasticsearch's encoded API key. `basic` on a
protocol other than `opensearch`, `elasticsearch` and `redis`, or `api_key` on one other than
`elasticsearch`, is refused.

A Pinecone connection's `base_url` is one index's host (`https://{index}-{project}.svc.{env}.pinecone.io`);
corpora name its namespaces. A Redis connection's `base_url` is `rediss://host[:port]` (TLS; port
6379 by default) or `redis://host[:port]`, with no path, database number or user: `rediss` is
`https` and `redis` is `http` under the rules above, so `redis://` needs `allow_private_network`,
and with a credential only a loopback IP literal. Redis TLS verifies the server against the
platform's roots; a private CA bundle (Redis Cloud's `redis_ca.pem`) is not offered. The https
rule for credentials, the egress policy and the scoped secret references apply as for model
connections. AWS SigV4 (Amazon OpenSearch Service) is not supported. A search client is built per
request, so an edit or a rotated key applies to the next search. Managed retrieval connection
setup and credential limits: [SEARCH-MANAGED.md](SEARCH-MANAGED.md). Corpus mapping: [SEARCH.md](SEARCH.md).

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
Pricing counts only when it is above zero for every token the resource can bill: input always,
and output when it generates or decides. A zero price is treated as no price. Only a connection that actually reaches a private network without a credential is exempt (a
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
