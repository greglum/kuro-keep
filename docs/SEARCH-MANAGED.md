# Managed search connections

Round 5c (#883) added Azure AI Search, Amazon Bedrock Knowledge Bases and Vertex AI Search to
`search.query`. The service receives the query text and ranks its own index. The middleware
checks app, user, corpus and document grants, builds filters, and checks returned visibility.
It does not call a separate embedding resource. These adapters retrieve text, not generated answers.

These adapters have fixture-server and local database coverage only. No paid service query or hosted
acceptance has been run against a real provider. Fixtures verify our wire contract;
they do not establish provider account setup, indexed field behavior or retrieval quality.

## Connection and corpus setup

Create the search connection, then a vector resource that names it. The console supplies a starting
mapping. Replace every placeholder before saving. The existing [search contract](SEARCH.md) defines
fields, grants and filters.

| Connection preset  | Endpoint and credential                                                                                                                | Corpus `collection`                         |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------- |
| `azure_ai_search`  | Service root `https://{service}.search.windows.net`; `api_key_header` (`api-key`) or bearer; dated `api_version`, default `2026-04-01` | Index name                                  |
| `bedrock_kb`       | Region; host role credentials with SigV4; optional endpoint override (Bedrock hosts only, below)                                      | Ten-character knowledge base ID             |
| `vertex_ai_search` | `https://{host}/v1/projects/{project}/locations/{location}/collections/{collection}/engines/{engine}`; bearer OAuth token reference    | Serving config ID, such as `default_search` |

Managed corpora omit `embedding_resource`, `embedding_model`, `model_version`, `dimension`,
`metric`, `tenant` and `database`. Bedrock and Vertex also omit `fields.text`: their result chunk
contains the text. Map `fields.document`, visibility and any filter fields to metadata that the
service returns. Field names are flat identifiers; Vertex also takes one `structData.` prefix
(`structData.doc_id`), sent in the filter as written, so an operator can switch forms by config.
A Vertex hit whose `structData` holds a key named `structData` or containing a `.` fails the
search (`502`): such a key can only be a decoy for a prefixed name. Bedrock `knowledge_base` is `custom` by default
(`vectorSearchConfiguration`); set it to `managed` for a fully managed knowledge base
(`managedSearchConfiguration`).

Azure searches the index's searchable fields with simple query syntax; `fields.text` maps the returned
chunk text and does not restrict which fields the index searches. An optional `vector_field` also
requests integrated text vectorization and combines those results with text search. The index must
have its vectorizer configured. Azure uses `preFilter`; filter and selected fields must be configured
on the index. Bedrock sends its structured retrieval filter. Vertex requests `CHUNKS` with relevance
scores; configure chunking and return the mapped metadata in `chunk.documentMetadata.structData`.
Missing or malformed required metadata fails the search. An OAuth token must be refreshed outside
the middleware; a static secret reference does not implement token renewal.

All three send visibility, fixed and app filters to the service. Returned hits are checked again
for visibility, fixed filters and document ID terms. This is a fail-closed check, not a substitute
for configuring exact, filterable metadata fields in the provider. No ingestion or index creation
API is included. Provision and verify the index with the provider's own tools.

## Pricing and usage

Set resource-level `micros_per_query` to a reviewed upper bound, in millionths of a US dollar, for
all charges one request can trigger. It is required, from 0 through 1,000,000. Include query-time
vectorization and other enabled per-query charges; do not copy a token price into this field.
Use zero only when this service configuration has no per-query charge. Capacity, storage and
indexing costs remain an operator responsibility. The console starts with `null`, which cannot
be saved, so the operator must make this decision.

A managed query requires an `Idempotency-Key`. The ledger reserves the whole bound before dispatch,
settles that bound for a successful or billable malformed response, and retains an unresolved hold
when dispatch may have occurred but its outcome is unknown. It does not invent token usage or
release an uncertain charge. A proven pre-dispatch failure releases the reservation. After the
reservation, a tracked owner task dispatches and settles the query, so a client that disconnects or
times out cannot leave the hold open: before dispatch the hold is released, after dispatch the
query still settles or ends unresolved. Inspect and
resolve uncertain holds through the existing accounting process. An operator who reconciles one to
`settled` without stating a cost settles it at the resource's `micros_per_query` (or, failing
that, the reservation's estimate), never at no cost.

Credentials, secret reads and SigV4 signing run before the send under their own deadline (10
seconds, or `sql_timeout_ms` if shorter). A failure or timeout there sends nothing, so the hold is
released. Cached AWS credentials are read without waiting on a refresh in progress elsewhere.

**Bedrock endpoints.** The signed headers carry the host role's session token, so a `bedrock_kb`
`base_url` may only be `https://bedrock-agent-runtime.{region}.amazonaws.com`, its `-fips` twin, or
an interface VPC endpoint `https://vpce-{id}.bedrock-agent-runtime.{region}.vpce.amazonaws.com`
(`{id}` of lowercase letters, digits and `-`), with no path, user or port, `{region}` being the
connection's. A loopback IP literal is accepted only with `dev_fixture_providers` (the fixtures).
Anything else is refused on save and at every search.

Responses use the same results shape and `trace.tier: "managed"`. Scores stay provider-native and
higher is better; compare rank within a response, not scores between providers. The managed path
caps `k` at the lowest of 100, `limits.vector_max_matches` (20 by default) and the resource's
`max_matches`. Bedrock query text is capped at
20,000 characters; other providers retain the 32,000-character contract.

## Filters and escapers

- Azure (`search/managed/azure.rs`): an OData `filter` string. String literals are `'…'` with each
  `'` doubled, the only escape OData has. String `in` uses `search.in(field, 'a|b', '|')`; the
  value list has no escape for its delimiter, so the adapter picks the first of `| , ; ~ ^ `` ` ``
  that no value contains, and refuses the search before sending (nothing charged) if every one
  appears. Numbers and booleans are written from their JSON form. Table tests cover quotes,
  injection-shaped values, backslashes and non-ASCII text.
- Bedrock (`bedrock.rs`): JSON `RetrievalFilter` leaves (`equals`, `in`, `greaterThan`,
  `greaterThanOrEquals`, `lessThan`, `lessThanOrEquals`) in `andAll`, visibility with grants an
  `orAll`. Both lists need two or more members, so one condition goes bare. Values are JSON data;
  there is no escaper.
- Vertex (`vertex.rs`): a filter expression. Text is `field: ANY("a", "b")`, numbers `field = n`
  and the comparisons, booleans `field = "true"`, joined with `AND`. Literals escape `\` and `"`
  (the reference's rule); control characters are refused before sending, since the reference
  does not say how to write them.

Sources for these rules (fetched 2026-10-30):
learn.microsoft.com/en-us/azure/search/query-odata-filter-orderby-syntax (escaping string
constants), /search-query-odata-search-in-function, /search-query-odata-filter;
docs.aws.amazon.com/bedrock/latest/APIReference/API_agent-runtime_RetrievalFilter.html,
/API_agent-runtime_Retrieve.html, /API_agent-runtime_KnowledgeBaseQuery.html (text up to 20,000),
/API_agent-runtime_KnowledgeBaseVectorSearchConfiguration.html (`numberOfResults` 1-100);
cloud.google.com/generative-ai-app-builder/docs/filter-search-metadata (filter grammar),
/docs/reference/rest/v1/projects.locations.collections.engines.servingConfigs/search (`pageSize`
at most 100 for most data) and /RelevanceScoreSpec. Bedrock endpoints:
docs.aws.amazon.com/general/latest/gr/bedrock.html ("Agents for Amazon Bedrock runtime APIs").

## Unconfirmed

Each of these is read from references, not observed against the service; the hit check turns a
wrong guess into a failed search (`502`), never a leaked document.

- Vertex filter keys: the reference's examples name a structured field bare (`category`), its prose
  says `structData.category`. The adapter sends the name as mapped; corpora may use either form.
- Vertex boolean and number literals: booleans as `"true"`/`"false"` follow the reference's
  examples; JSON numbers such as `1e300` are sent as written.
- Azure `search.in` with a custom delimiter: whether spaces around values are kept.
- Bedrock: the SigV4 signing name `bedrock` for `bedrock-agent-runtime` is the Bedrock runtime
  SDK's (read from `aws-sdk-bedrockruntime` 1.152.0); the agent-runtime SDK is not in the tree.
  Whether every vector store behind a knowledge base applies the filter before similarity
  ranking: AWS describes metadata filtering as a pre-filter, without a per-store guarantee.
- Prices: Azure dedicated tiers are not billed per query (semantic ranker is, per 1,000 requests);
  a third-party summary gives Vertex AI Search $1.50 or $4.00 per 1,000 queries, not checked on
  Google's pricing page; no Bedrock `Retrieve` price was found. Set `micros_per_query` from the
  provider's own pricing page.

Live status: Azure AI Search, Bedrock Knowledge Bases and Vertex AI Search NOT RUN (all three
are paid cloud services; no call was made).

## Sources and remaining acceptance

References checked 2026-10-30:

- [Azure Documents Search REST API](https://learn.microsoft.com/en-us/rest/api/searchservice/documents/search-post?view=rest-searchservice-2026-04-01)
  and [query-time vectorization](https://learn.microsoft.com/en-us/azure/search/vector-search-how-to-query).
- [Bedrock retrieval configuration](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_agent-runtime_KnowledgeBaseRetrievalConfiguration.html)
  and [managed knowledge base queries](https://docs.aws.amazon.com/bedrock/latest/userguide/kb-managed-test-config.html).
- [Vertex search results](https://docs.cloud.google.com/generative-ai-app-builder/docs/preview-search-results)
  and [chunk result fields](https://docs.cloud.google.com/generative-ai-app-builder/docs/reference/rest/v1/SearchResult).

Managed fixed-price reservations use the same deployment ceiling as token-priced calls. The
adapters were merged in #883 with its review fixes (hit decoy refusals, Bedrock endpoint rules,
reconciliation at the managed price). Before enabling a provider,
verify real filter/index behavior, credentials, token renewal where needed, pricing and approved
budget with an explicitly authorized service query. Paid acceptance remains NOT RUN.
