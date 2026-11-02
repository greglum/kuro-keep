# Search store adapters

`search.query` adapters (`crates/resources/src/search/`): the middleware embeds the query and the
store ranks. Contract, corpus mapping and visibility rules: [SEARCH.md](SEARCH.md). Connections
and auth: [CONNECTIONS.md](CONNECTIONS.md), "Search connections". Addresses: [EGRESS.md](EGRESS.md).

**Exact-match mappings are required.** The visibility field and the document id field must match
exactly in the store: Qdrant `keyword` payload index, OpenSearch and Elasticsearch `keyword`
fields, Weaviate `text` properties with `field` tokenization, Milvus VARCHAR, Redis `TAG
CASESENSITIVE` attributes, and on Pinecone a single string value, never a list (Pinecone matches
a list when any element matches). The hit check compares the returned values exactly for `eq`
and `in`, and as numbers for the range ops; where a store matches more loosely (case folding, tokenizing, list membership), the check fails those
searches with `502 upstream_failed` rather than letting a looser match through.

Every store failure (connect, status, error code, oversized or unreadable answer, a hit outside
the filters) is `502 upstream_failed` with a fixed logged cause; an unreadable store credential is
`503 unavailable`; store error bodies are never read. Answers are capped at 64 KiB plus 256 KiB per
requested hit (16 MiB at most). `sql_timeout_ms` bounds the whole request, so a store that
trickles its answer cannot hold a search; connects take at most 5 seconds.

**Dotted field names.** Qdrant, OpenSearch, Elasticsearch and Chroma take field names with `.`
(the other stores refuse them at save). The hit check reads the document id, visibility and
fixed-filter fields the way each store reads the name (`hit_check::Keys`), so a document cannot
plant a key the store never filtered on:

- Qdrant reads `a.b` as a path (key `b` inside key `a`); a key that itself holds a dot along that
  path fails the search. Vertex's `structData.` form is read the same way (`managed/vertex.rs`).
  Whether Qdrant can filter on a literal dotted key is not documented and was not checked.
- OpenSearch and Elasticsearch expand dots into objects at index time, so `{"a.b": 1}` and
  `{"a": {"b": 1}}` are one field and the filter matched either. Either spelling is read; a hit
  that spells the field more than one way fails the search. How Elasticsearch `subobjects: false`
  treats a fully nested document was not checked.
- Chroma metadata is flat, so `a.b` is one literal key; nested values are never read.

Sources (fetched 2026-11-01, not verified live): qdrant.tech/documentation/concepts/filtering/,
elastic.co/docs/reference/elasticsearch/mapping-reference/subobjects and /mapping-source-field,
docs.opensearch.org/latest/mappings/mapping-parameters/disable-objects/,
docs.trychroma.com/reference/where-filter, and qdrant/qdrant issue 2336.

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

- **Weaviate** (`search/weaviate.rs`, REST search). `POST {base}/v1/search/{collection}/near-vector`
  with `vector`, `limit`, `where`, `returnProperties` (the mapped fields), `returnMetadata:
  ["distance"]`, and `targetVector` (`vector_field`) and `tenant` when mapped. `where` leaves are
  `{path: [name], operator, value<Type>}` combined with `And` and `Or`; an `in` term is an `Or` of
  `Equal` leaves (not `ContainsAny`, whose array form is unconfirmed). Weaviate refuses a value field
  that does not match the property type (a `400` such as "cannot use valueInt on type number",
  seen live), so the declared type picks it: `integer` is `valueInt`, `number` `valueNumber`,
  `bool` `valueBoolean`, `string` `valueText`. Weaviate pre-filters (an allow-list from the
  inverted index, then the vector search). Answer: `results[]` with `properties` and
  `metadata.distance` (lower is closer); the envelope `id` is Weaviate's UUID, so the document id
  is a property. Field names take no `.` (nested filters are a server preview). Auth: bearer. The
  REST search API is a Weaviate preview: open source enables it by default from 1.39.7 and has the
  `near-vector` route from 1.39.8; field names "may still change". GraphQL is not used: it is
  deprecated (2026-10-26) and its filters are query text with no documented variables. Sources:
  docs.weaviate.io/weaviate/api/rest/search/POST/search/%7Bcollection%7D/near-vector,
  /weaviate/api/graphql/migration, /weaviate/api/graphql/filters, /weaviate/concepts/filtering and
  docs.weaviate.io/deploy/configuration/oidc (fetched 2026-10-30).
- **Milvus** (`search/milvus.rs`, REST API v2). `POST {base}/v2/vectordb/entities/search` with
  `collectionName`, `dbName` (`database`), `data: [vector]`, `annsField` (`vector_field`, required),
  `limit`, `outputFields`, `filter` and `exprParams`. The filter is an expression string; it holds
  only operator-checked field names (letters, digits, `_`; no `.`), the operators `==`, `in`, `>`,
  `>=`, `<`, `<=`, `and`, `or`, parentheses and `{pN}` placeholders. Every value, and the list of
  granted ids, goes in `exprParams` (filter templating), so no escaper exists; a test checks that
  hostile values reach `exprParams` intact and never the expression. Milvus filters before the
  vector search. It answers errors with HTTP 200 and a non-zero `code`, and any `code` but `0`
  fails the search, so a server that ignores `exprParams` fails closed. Minimum server: Milvus 3.0,
  the first whose REST reference lists `exprParams`; on 2.6 filtered searches are expected to fail
  with `502`, not verified live. Answer: `data[]` with `distance` and the output fields flat.
  Score direction from `metric` (`cosine` and `dot` for `IP`: higher is better; `euclid` for `L2`:
  lower). Map `fields.document` to a VARCHAR field: int64 keys above 2^53 lose precision in JSON.
  Auth: bearer (`user:password` or an API key). Sources:
  milvus.io/api-reference/restful/v3.0.x/v2/Vector%20(v2)/Search.md (lists `exprParams`), the v2.6.x
  page of the same reference (does not), milvus.io/docs/filtering-templating.md,
  /docs/v2.6.x/filtered-search.md, /docs/v2.6.x/metric.md and /docs/v2.6.x/basic-operators.md
  (fetched 2026-10-30); HTTP 200 on errors also from GitHub milvus-io/milvus issue 50353.
- **Pinecone** (`search/pinecone.rs`). `POST {index_host}/query` with `namespace` (the corpus's
  `collection`; `__default__` names the default namespace), `vector`, `topK`, `filter`,
  `includeMetadata: true` and `includeValues: false`, and the header `X-Pinecone-Api-Version:
  2026-07` (the latest stable version; without it Pinecone uses its oldest supported one). The
  filter is `{key: {$op: value}}` (`$eq`, `$in`, `$gt`, `$gte`, `$lt`, `$lte`), several in `$and`,
  visibility with grants an `$or`; Pinecone applies it before scoring (single-stage). `/query` has
  no field list, so Pinecone returns all of a record's metadata; only the mapped fields are read.
  Metadata is flat, so field names take no `.`. `$in` takes at most 10,000 values (the middleware
  sends at most 1,024 grants). Answer: `matches[]` with `id`, `score` and `metadata`, most similar
  first. `score_order` is `higher_is_better` for `metric` `cosine` or `dot`, and `unknown` otherwise:
  the current reference says a higher score is more similar for every metric, older guides said the
  lowest euclidean score is most similar. Auth: the `api-key` header. Sources:
  docs.pinecone.io/reference/api/2026-07/data-plane/query, /reference/api/versioning,
  /guides/search/filter-by-metadata, /guides/search/semantic-search,
  /reference/api/database-limits/operation-limits and /guides/index-data/indexing-overview
  (fetched 2026-10-30).
- **Redis** (`search/redis.rs`, `search/resp.rs`; Redis 8 or Redis Stack query engine). One RESP2
  connection per search: `AUTH user password` when the connection has a `basic` credential, then
  `FT.SEARCH {index} "(filter)=>[KNN k @{vector_field} $vec AS __mw_distance]" RETURN … SORTBY
  __mw_distance LIMIT 0 k PARAMS … DIALECT 2`. Query syntax is text, so it holds only
  operator-checked attribute names (no `.`), operators and `$pN` names; every value is a `PARAMS`
  argument, sent length-prefixed and bound by the engine as one value, and the vector is FLOAT32
  little-endian bytes. Strings and booleans are TAG attributes (`@f:{$p}`, `in` as `@f:{$a | $b}`,
  booleans stored as `true`/`false`), numbers NUMERIC (`@f:[$p $p]` for `eq`, `($p` exclusive
  bounds, `in` an OR of ranges); visibility is `(@vis:{$p} | @doc:{$g0 | …})`. No escaper exists,
  as for Milvus. The KNN clause ranks only documents that pass the filter. The reply is `[total,
  key, [field, value, …], …]`; the score is the KNN distance (lower is closer). TAG matching folds
  case unless the attribute is `CASESENSITIVE`, so make the id and visibility attributes
  `CASESENSITIVE` or the hit check fails folded matches. HASH indexes were checked; JSON indexes
  are unverified. `__mw_distance` is reserved as a field name. Sources:
  redis.io/docs/latest/develop/ai/search-and-query/vectors/,
  /develop/ai/search-and-query/advanced-concepts/query_syntax/, /advanced-concepts/escaping/,
  /advanced-concepts/dialects/, redis.io/docs/latest/commands/ft.search/ and /commands/auth/
  (fetched 2026-10-30).

The Redis transport is the middleware's own (`resp.rs`), not the `redis` crate, which reads
replies without a size bound; replies count against the HTTP stores' cap. Reply values are text:
declared numbers and booleans are converted for the hit check, but the document id and visibility
fields stay strings, so a grant for `007` never matches a document `7`.

**MongoDB Atlas Vector Search is deferred** (Greg, 2026-10-30). It has no HTTP query API (the
Atlas Data API reached end of life on 2025-09-30), and the `mongodb` crate (3.9.1) resolves every
host itself, replica-set members included, with no hook for a caller's resolver or socket, so it
cannot be held to the egress rules. The future route is the crate's `socks5_proxy` option pointed
at an in-process loopback SOCKS5 proxy that resolves and checks each destination (`mongodb+srv`
refused). Sources: mongodb.com/docs/vector-search/query/aggregation-stages/vector-search-stage.md,
/docs/atlas/app-services/data-api/data-api-deprecation/ and docs.rs/mongodb/3.9.1 (2026-10-30).

Live checks (2026-10-30, local Docker, one at a time, containers and images removed after). Round
5a: each request shape the adapters send was replayed with curl against a three-document collection, with and
without a granted restricted id, and the answer shape the adapters read was confirmed.

| Store | Image | Result |
| --- | --- | --- |
| Qdrant | `qdrant/qdrant:v1.20.0` | PASS: filter, `match.any`, `range`, nested `should`, `api-key` (401 without it) |
| OpenSearch | `opensearchproject/opensearch:3.9.0` (lucene engine) | PASS: k-NN filter, nested `should` with `minimum_should_match`, Basic (401 without it) |
| Elasticsearch | `docker.elastic.co/elasticsearch/elasticsearch:9.5.5` | PASS: `knn.filter`, `ApiKey` (401 without it) |
| Chroma | `chromadb/chroma:1.5.9` | PASS: `where` with `$and`, `$or`, `$in`, `$gte`; a single clause without `$and`. Token auth NOT RUN (server auth not configured) |
| Weaviate | `semitechnologies/weaviate:1.39.8` | PASS (request replay with curl): `near-vector` with `where` `And`/`Or`, `valueText`, `valueInt` on `int`, `valueNumber` on `number` (the mismatch is a `400`), a hostile text value matched exactly, visibility with and without a grant, answer shape. Bearer auth NOT RUN |
| Milvus | `milvusdb/milvus:v2.6.25`, `v3.0.3` | NOT RUN: both standalone images crashed at start (SIGSEGV) under Docker on this arm64 Mac, so `exprParams` support is unverified on every version |
| Pinecone | none (managed only) | NOT RUN: no local image, and no paid call |
| Redis | `redis:8.2.2` | PASS (the adapter's own `resp.rs` and `redis.rs` code, run from a temporary test against the server, not the full route; and a request replay): visibility with and without a grant, the fixed filter, TAG `in` with hostile values (`a} \| @visibility:{restricted` matched only itself), exclusive and inclusive numeric bounds through parameters, numeric `in`, `*` with no filter, the reply budget, the egress refusal of loopback without the flag. TLS and a successful `AUTH` NOT RUN (a wrong `AUTH` answers an error reply) |
| MongoDB Atlas | `mongodb/mongodb-atlas-local` | NOT RUN: deferred (above) |

Not verified live: the full middleware path against these images (the conformance suite runs it
against the fixture), OpenSearch on the `faiss` engine, Qdrant point ids other than integers,
number equality on Qdrant float payloads (Qdrant documents `match` for keyword, integer and bool),
and Chroma's maximum `n_results`.

