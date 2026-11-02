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

Each request carries the corpus's fixed filter, the app's typed filter and the visibility filter
inside the store's own search, as JSON data, or, for the two stores whose filter is query text
(Milvus and Redis), as bound parameters beside text that holds only operator-checked field names;
each answer is read for the mapped fields only. Every store failure (connect, status, error code, oversized or unreadable answer, a hit outside the visibility filter) is `502
upstream_failed` with a fixed logged cause; an unreadable store credential is `503 unavailable`; store error bodies and error replies are never read. Answers are capped at
64 KiB plus 256 KiB per requested hit (16 MiB at most). The deployment's `sql_timeout_ms` bounds
the read and the whole request (a total deadline, so a store that trickles its answer cannot hold
a search); connects take at most 5 seconds. A hit outside the visibility filter, the fixed filter
or the app's `document_id` terms fails the search ([SEARCH.md](SEARCH.md), "Visibility").

**Dotted field names.** Qdrant, OpenSearch, Elasticsearch and Chroma take field names with `.`
(the other stores refuse them at save). The hit check reads the document id, visibility and
fixed-filter fields the way each store reads the name (`hit_check::Keys`), so a document cannot
plant a key the store never filtered on:

- Qdrant reads `a.b` as a path: key `a`, then key `b` inside it (filtering, "Nested key"; payload
  projection takes the same dot notation). A key that itself holds a dot along that path (`"a.b"`
  at the top, or `"b.c"` inside `a` for `a.b.c`) fails the search. Whether Qdrant can filter on a
  literal dotted key at all is not documented on those pages and was not checked live. Vertex's
  `structData.` form is read the same way (`managed/vertex.rs`).
- OpenSearch and Elasticsearch expand dots in document field names into objects at index time, so
  `{"a.b": 1}` and `{"a": {"b": 1}}` are one field `a.b`, and the k-NN filter matched either;
  `_source` returns the document as sent, in either spelling. Either is read; a hit that spells
  the field more than one way fails the search, since the store matched any of the values.
  OpenSearch `disable_objects: true` flattens nested input to the same dotted field. Elasticsearch
  `subobjects: false` keeps dots as leaf names (its page shows dotted leaves inside the object and
  flattens nested mappings); whether it flattens a fully nested document the same way is not
  stated there and was not checked.
- Chroma metadata is flat: values are strings, numbers, booleans or arrays of them, never objects,
  and `where` names a metadata key as written. `a.b` is one literal key; nested values are never
  read.

Sources (fetched 2026-11-01): qdrant.tech/documentation/concepts/filtering/,
elastic.co/docs/reference/elasticsearch/mapping-reference/subobjects and /mapping-source-field,
docs.opensearch.org/latest/mappings/mapping-parameters/disable-objects/ and
docs.trychroma.com/reference/where-filter. From search excerpts the same day: Qdrant's nested
`with_payload` keys (qdrant/qdrant issue 2336, closed as completed), Elasticsearch's object field
page (/mapping-reference/object) and Chroma's `validate_metadata` in chromadb/api/types.py
(github.com/chroma-core/chroma). Not verified live.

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
  granted ids, goes in `exprParams` (filter templating), so no value is written into the
  expression and no escaper exists: a test sends quotes, backslashes, braces, `|`, `@`, `*`,
  newlines, a placeholder-shaped string and non-ASCII text, and checks they reach `exprParams`
  intact and never the expression. Milvus filters before the vector search. It answers application
  errors with HTTP 200 and a non-zero `code`; any `code` other than `0` fails the search, so a
  server that does not fill `exprParams` in fails closed (a filter parse error) rather than
  searching unfiltered. Minimum server: Milvus 3.0, the first version whose REST reference lists
`exprParams`. On 2.6 and earlier, filtered searches (every search of a corpus with field
visibility, a fixed filter or app terms) are expected to fail with `502 upstream_failed`; not
verified live (below). Answer: `data[]` with `distance` and the output fields flat. Score
  direction from `metric` (`cosine` and `dot` for `IP`: higher is better; `euclid` for `L2`:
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
  for the same reason as Milvus, with the same hostile-value test. The KNN clause ranks only
  documents that pass the filter (hybrid pre-filter). The reply is `[total, key, [field, value, …],
  …]`; values come back as text, so declared numbers and booleans are converted before the hit
  check. The score is the KNN distance (lower is closer). TAG matching folds case unless the
  attribute is `CASESENSITIVE`; make the id and visibility attributes `CASESENSITIVE` (the hit check
  compares exactly and would fail a folded match). HASH indexes are what was checked; JSON indexes
  are unverified. `__mw_distance` is reserved as a field name. Sources:
  redis.io/docs/latest/develop/ai/search-and-query/vectors/,
  /develop/ai/search-and-query/advanced-concepts/query_syntax/, /advanced-concepts/escaping/,
  /advanced-concepts/dialects/, redis.io/docs/latest/commands/ft.search/ and /commands/auth/
  (fetched 2026-10-30).

The Redis transport is the middleware's own (`resp.rs`, about 250 lines with its tests), not the `redis` crate.
The crate (1.8.1, BSD-3-Clause) can take a caller-opened stream, but it reads replies without a
size bound, so a byte-counting wrapper would be needed anyway; one command needs only a small
RESP2 codec. `resp.rs` resolves the host, checks every address with the egress rules, connects to
a checked address, adds TLS with rustls and the platform's roots for `rediss://`, and reads replies
against the same cap as the HTTP stores (a bulk or array count past the remaining budget is
refused before it is read; every parsed array element is also charged 32 bytes, about its size in
memory, so a reply of many tiny elements cannot hold more than the cap; nesting is limited to four
levels). Reply values are text: declared numbers and booleans are converted for the hit check, but
the document id and visibility fields stay strings even when also declared as numbers, so a grant
for `007` never matches a document `7`.

**MongoDB Atlas Vector Search is deferred** (Greg, 2026-10-30). It has no HTTP query API (the Atlas Data API reached
end of life on 2025-09-30), and the `mongodb` crate (3.9.1) resolves every host itself with the
system resolver, including replica-set members it discovers from the server, with no hook for a
caller's resolver or socket. It cannot be held to the pinned egress rules. The one route found is
the crate's `socks5_proxy` option pointed at an in-process SOCKS5 proxy on loopback that resolves
and checks each destination (with `mongodb+srv` refused, since SRV lookups bypass the proxy). That
loopback egress proxy is the documented future route. Sources:
mongodb.com/docs/vector-search/query/aggregation-stages/vector-search-stage.md,
/docs/atlas/app-services/data-api/data-api-deprecation/ and docs.rs/mongodb/3.9.1 (fetched
2026-10-30).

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

