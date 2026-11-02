# Search: the `search.query` contract

One operation searches every store, so "answer with sources" works the same on any of them.
Round 5 ships the vector tier: the middleware embeds the query (an accounted `model.embed`) and the
store ranks. Stores: pgvector (the middleware's own), Qdrant, OpenSearch k-NN, Elasticsearch kNN and
Chroma (5a), and Weaviate, Milvus, Pinecone and Redis (5b). Routes: `crates/resources/src/lib.rs`.
Code: `crates/resources/src/search/` (`mod.rs` handlers and admission, `vector_tier.rs` the
embedded query, `managed/` the managed tier, `hit_check.rs` the check on every hit, `filter.rs`,
`config.rs` corpus mapping, `store.rs`, one file per store, `resp.rs` the Redis connection,
`pgvector.rs`, `view.rs`). Wire details, sources and live
checks per store: [SEARCH-STORES.md](SEARCH-STORES.md).

## Route and body

`POST /_mw/api/v1/search/{resource}/query` with an `Idempotency-Key` (the query embedding is paid):

```json
{
  "corpus": "handbook",
  "query": "visitor hours",
  "k": 5,
  "filter": [
    { "field": "year", "op": "gte", "value": 2020 },
    { "field": "document_id", "op": "in", "value": ["public-guide", "maps"] }
  ]
}
```

Answer:

```json
{
  "request_id": "…",
  "corpus": "handbook",
  "results": [
    {
      "text": "Trail maps and visitor hours…",
      "source": {
        "document_id": "public-guide",
        "title": "Public guide",
        "uri": "handbook/public",
        "chunk": 0
      },
      "score": 0.81,
      "metadata": { "year": 2023 }
    }
  ],
  "trace": {
    "tier": "vector",
    "adapter": "qdrant",
    "score_order": "higher_is_better",
    "visibility": "filtered_before_ranking",
    "k_requested": 5,
    "k_returned": 1
  },
  "usage": { "state": "settled", "input_tokens": 3, "…": "…" }
}
```

- Results come in the store's order. Scores are the store's own (pgvector `1 - cosine distance`,
  OpenSearch and Elasticsearch `_score`, Qdrant and Pinecone `score`, Chroma, Weaviate, Milvus and
  Redis distance) and are never converted. `trace.score_order` says which way they point
  (`lower_is_better` for Chroma, Weaviate and Redis; from `metric` on Qdrant, Milvus and Pinecone,
  `unknown` without it, and on Pinecone for any metric but `cosine` and `dot`).
  Rank by position, not by comparing scores across resources.
- `source.chunk` is pgvector's chunk number; stores keep chunks as records, so it is `null`.
- `metadata` holds only the fields the corpus declares, and only string, number and boolean values.
- `k_returned` below `k_requested` is normal: filters and visibility can leave fewer matches.
- `trace.visibility` is `all_corpus` for a store corpus mapped that way (below).

Grants: `search.query` app and user grants on the vector resource, app and user corpus grants, and
`model.embed` grants on the corpus's embedding resource. Restricted documents need a user document
grant. Admission order and refusals match the other paid routes: an unknown top-level key is
`422 unsupported_option` at its pointer, an empty or over-long `corpus`, or a bad `query` or
`k`, is `422 validation_failed`, a corpus without app and user corpus grants is `403 forbidden`,
an unknown one is `404 not_found`, and an embedding resource whose model, version or dimension
differ from the corpus's is `422 unsupported_capability` before anything is reserved. A store that fails after the embedding
was charged is `502 upstream_failed`; the embedding stays settled. A store credential that cannot
be read is `503 unavailable`.

### The original route

`POST /_mw/api/v1/vector/{resource}/search` keeps its body (`{corpus, query, k, filters:
{documents}}`), its answer (`{corpus, matches: [{document_id, title, source_ref, chunk, text,
score}], usage}`) and its `vector.search` grants, on pgvector resources only. It runs the same code
as `search.query`, and `filters.documents` takes the filter language's caps (at most 64 ids of
at most 256 characters each; `422 validation_failed` otherwise). A store resource answers it with
`422 unsupported_capability`. Existing apps need no change.

Idempotency across the 5a upgrade: the `Idempotency-Key` header format is unchanged, but 5a
changed what the stored request hash covers on this route (it now includes the operation name and
the typed filter terms, where earlier releases hashed `filters.documents` as written). A request first sent
before the upgrade and retried after it with the same key answers `409 idempotency_conflict`
instead of replaying, until the key expires. Retry such a request with a new key.

Migration `2005_search_query.sql` adds `search.query` to the stored capabilities of every
existing pgvector revision (admission checks them), and a `search.query` grant beside every
existing `vector.search` app and user grant (same app or person and resource; additive, `ON CONFLICT DO
NOTHING`; the `vector.search` rows are never changed or deleted), so everyone who could search
can call the new route. Corpus and document grants are keyed by resource and need nothing. Grants
made after the migration are separate: grant `search.query` for the new route. The local demo seed
grants both on `docs-vector`, and the end-to-end checks call both routes.

## Filters

A list of terms, ANDed. Each names a field the corpus declares, an op and a value:

| Field type | Ops                                  | Value                                              |
| ---------- | ------------------------------------ | -------------------------------------------------- |
| `string`   | `eq`, `in`                           | a string of 1-256 characters; `in`: a list of 1-64 |
| `number`   | `eq`, `in`, `gt`, `gte`, `lt`, `lte` | a JSON number; `in`: a list of 1-64                |
| `integer`  | `eq`, `in`, `gt`, `gte`, `lt`, `lte` | a whole JSON number; `in`: a list of 1-64          |
| `bool`     | `eq`                                 | `true` or `false`                                  |

Every corpus declares `document_id` (string). A store corpus adds its declared `metadata` fields;
pgvector has `document_id` only. At most 16 terms. No `ne`, `nin`, `not`, `or`, `exists`, prefix
or contains: stores disagree on how they treat missing keys (Chroma's `$nin` matches them), so
they are left out. Refusals: an undeclared field is `unsupported_option` at `/filter/{i}/field`,
an op the field's type does not take is `unsupported_option` at `/filter/{i}/op`, and a value of
the wrong type is `validation_failed` at `/filter/{i}/value`. `GET /_mw/api/v1/app` lists each
corpus's fields as `filters: {name: {type, ops}}`.

`integer` exists for stores that type numbers: Weaviate refuses a `number` value on an `int`
property and the reverse, so declare Weaviate `int` properties as `integer`. Elsewhere it filters
like `number`.

Values travel as data in most stores: JSON values in the store's filter object, or bound
parameters for pgvector, Milvus (`exprParams`) and Redis (`PARAMS`), whose filters are query text.
That text holds only operator-checked field names, operators and parameter names, never a value.
Azure AI Search (OData) and Vertex AI Search take no parameters, so their adapters write values
into the filter text as escaped literals; the escapers are the injection surface there
([SEARCH-MANAGED.md](SEARCH-MANAGED.md), "Filters and escapers"). Field names come
from the operator's mapping, never from the request.

## Visibility

Restricted documents are filtered inside the store query, before ranking, never afterwards:

- pgvector: the SQL `WHERE` keeps `visibility = 'corpus'` documents and the user's granted ids.
- Qdrant: a nested filter in `filter.must` whose `should` holds the public match and the granted
  ids (`match.any`).
- OpenSearch and Elasticsearch: a nested `bool` with `should` and `minimum_should_match: 1` inside
  the k-NN clause's `filter`. OpenSearch applies it during the search only on the `faiss` and
  `lucene` engines. On another engine none of the filter runs in the store: not visibility, not
  the operator's fixed filter, not the app's terms. The hit check below then fails searches whose
  hits break visibility, the fixed filter or `document_id` terms, but app metadata terms would go
  unapplied, so use only `faiss` or `lucene` indexes.
- Chroma: `where` with `$or` of the public match and `$in` of the granted ids.
- Weaviate: `where` with an `Or` of the public `Equal` and one `Equal` per granted id, inside the
  outer `And`. Weaviate pre-filters.
- Milvus: `(visibility == {p} or doc in {g})` ANDed into the `filter`, the values in `exprParams`.
  Milvus filters before the vector search.
- Pinecone: `filter` with `$or` of the public `$eq` and `$in` of the granted ids. Pinecone
  filters before scoring.
- Redis: `(@visibility:{$p} | @doc:{$g0 | …})` in the KNN pre-filter, the values in `PARAMS`.
  TAG matching folds case unless the attribute is `CASESENSITIVE`: make the id and visibility
  attributes `CASESENSITIVE`, or the hit check below fails searches whose matches differ in case.

Every store above expresses visibility inside its own query before ranking, so no store refuses
restricted documents.

A user with no document grants sends the public match alone. Every store hit is checked on its
returned payload: a hit that is neither public nor granted, or that fails the operator's fixed
filter or the app's `document_id` terms, means the store ignored a filter. `eq` and `in` need an
exact match, and numbers compare as numbers; `gt`, `gte`, `lt` and `lte` hold only for a number
in range. A missing or array value fails every op. The search fails with `502 upstream_failed`
and nothing is returned. The check applies to `all_corpus` corpora too. Fixed-filter fields are
declared metadata, so they are always requested; a fixed-filter field must hold a single value.
A user with more than 1,024 document grants on one store corpus is refused (`503`), since the ids
travel in the request; an `all_corpus` corpus sends no grants, so it has no such limit.

## Corpus mapping (store resources)

A vector resource takes either the pgvector form (`database_url`, `schema`) or the store form:

```json
{
  "connection": "qdrant-main",
  "max_matches": 20,
  "corpora": [
    {
      "id": "handbook",
      "title": "Field handbook",
      "collection": "handbook-v3",
      "vector_field": "embedding",
      "metric": "cosine",
      "embedding_resource": "embed-small",
      "embedding_model": "text-embedding-3-small",
      "model_version": "1",
      "dimension": 1536,
      "fields": {
        "document": "doc_id",
        "text": "body",
        "title": "title",
        "source": "url"
      },
      "visibility": { "field": { "name": "visibility", "public": "corpus" } },
      "metadata": [
        { "name": "year", "type": "number" },
        { "name": "team", "type": "string" }
      ],
      "fixed_filter": [{ "field": "team", "op": "eq", "value": "field" }]
    }
  ]
}
```

- `collection`: the Qdrant, Weaviate or Milvus collection, the OpenSearch, Elasticsearch or Redis
  index (one name: no wildcard or comma; letters, digits, `.`, `_` and `-`, plus `:` in Redis index
  names only, since only Redis takes the index outside a URL), the Chroma collection id (a UUID), or the Pinecone
  namespace (`__default__` for the default one; the connection's base URL is the index host).
  Chroma also takes `tenant` and `database` (default `default_tenant` and `default_database`);
  Weaviate takes `tenant` (a multi-tenant collection); Milvus takes `database` (`dbName`).
- `vector_field`: required on OpenSearch, Elasticsearch, Milvus and Redis; the named vector on
  Qdrant and Weaviate (optional); not taken by Chroma or Pinecone. `metric` is the collection's
  distance on Qdrant, Milvus and Pinecone (`cosine`, `dot` for Milvus `IP` and Pinecone
  `dotproduct`, `euclid` for `L2` and `euclidean`, `manhattan`) and sets `score_order`.
- Weaviate, Milvus, Pinecone and Redis take field names without `.`: nested filters are a Weaviate
  preview, Milvus reaches JSON keys another way, Pinecone metadata is flat, and Redis attributes
  are aliases. Redis reserves `__mw_distance`.
- `embedding_*` and `dimension` record how the store's vectors were made. Every search checks
  them against the embedding resource before it reserves anything.
- `fields`: payload keys for the document id (what document grants name), text, title and
  source. Chroma takes no `text`: its stored document is the text. For the fields the hit check
  relies on (document id, visibility, fixed filter), a dot reaches a nested key on Qdrant,
  OpenSearch, Elasticsearch and Vertex (`structData.` form); on Chroma, whose metadata is flat,
  it is part of the key; an array or value along the path fails the search. Display fields
  (text, title, source, metadata) read the flat key first, then the nested one.
- `visibility`: `{"field": {"name", "public"}}` (a document whose field equals `public` is
  corpus-visible; any other needs a document grant), or `"all_corpus"` (every document in the
  collection is visible to anyone with the corpus grants; document grants have no effect).
- `metadata`: the fields apps may filter on and receive, with their types. Nothing else in the
  payload is requested or returned, except on Pinecone, whose `/query` returns all of a record's
  metadata: the middleware reads the mapped fields and drops the rest, but the rest crosses the
  network to the middleware.
- `fixed_filter`: operator terms ANDed onto every search of the corpus (a tenant, say), under the
  same rules as app terms, and checked again on every returned hit.

The store must index the visibility and id fields for exact matches (Qdrant `keyword` payload
index, OpenSearch and Elasticsearch `keyword` fields, Weaviate `text` with `field` tokenization,
Milvus VARCHAR, Redis `TAG CASESENSITIVE`, Pinecone string metadata); an analyzed or tokenized text
field would not match exactly. A field that the hit check reads (the document id, visibility or a
fixed-filter field) with a `.` in its name is read the way the store reads it: on Qdrant only as a
nested path, so a hit holding a dotted key along the path fails the search; on OpenSearch and
Elasticsearch in either spelling, failing the search when a hit holds more than one; on Chroma as
one literal key ([SEARCH-STORES.md](SEARCH-STORES.md), "Dotted field names"). The middleware does not ingest into stores: operators load collections with the
store's own tools. `GET /api/v1/admin/resources/{id}/corpora` lists a store resource's mapping
(without counts); the server's `load-corpus` command refuses a store resource.

Saving checks the mapping, that the connection exists and is a search connection, and the rules
that depend on its protocol. Corpus ids are 1-64 letters, digits, `-` or `_`.

## Capability matrix

Search resources carry a `search.query` entry, in `GET /_mw/api/v1/app` (when `search.query` is
granted) and at `GET /api/v1/admin/resources/{id}/capabilities`:

```json
{
  "search.query": {
    "options": {
      "corpus": { "type": "string" },
      "query": { "type": "string", "minLength": 1, "maxLength": 32000 },
      "k": { "type": "integer", "minimum": 1, "maximum": 20 },
      "filter": {
        "type": "array",
        "maxItems": 16,
        "items": { "required": ["field", "op", "value"] }
      }
    },
    "tier": "vector",
    "adapter": "qdrant",
    "filter_ops": {
      "string": ["eq", "in"],
      "number": ["eq", "in", "gt", "gte", "lt", "lte"],
      "integer": ["eq", "in", "gt", "gte", "lt", "lte"],
      "bool": ["eq"]
    },
    "max_in_values": 64
  }
}
```

## Managed retrieval and limits

Round 5c adds Azure AI Search, Bedrock Knowledge Bases and Vertex AI Search with the same result
shape and `trace.tier: "managed"`. They use reviewed per-query pricing and no separate embedding
resource. Setup, accounting and acceptance limits: [SEARCH-MANAGED.md](SEARCH-MANAGED.md).

MongoDB Atlas Vector Search is deferred: it
has no HTTP query API, and the `mongodb` driver resolves hosts itself, so it cannot be held to the
egress rules; a loopback SOCKS5 egress proxy is the documented future route
([SEARCH-STORES.md](SEARCH-STORES.md)). Milvus needs 3.0 or later (filter templating over REST);
on 2.6, filtered searches fail with `502`. Azure AI Search searches by keyword (simple query
syntax over the index's searchable fields) and, with `vector_field`, runs a hybrid search
([SEARCH-MANAGED.md](SEARCH-MANAGED.md)). Keyword and hybrid search on the self-hosted stores,
reranking, vendor passthrough options, ingestion into stores, OpenSearch with AWS SigV4, Weaviate GraphQL, Redis JSON
indexes (unverified) and custom CA bundles for Redis TLS are not offered.
