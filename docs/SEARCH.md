# Search: the `search.query` contract

One operation searches every store, so "answer with sources" works the same on any of them. On
the vector tier the middleware embeds the query (an accounted `model.embed`) and the store ranks:
pgvector (the middleware's own), Qdrant, OpenSearch k-NN, Elasticsearch kNN, Chroma, Weaviate,
Milvus, Pinecone and Redis. On the managed tier the service ranks the query text
([SEARCH-MANAGED.md](SEARCH-MANAGED.md)). Code: `crates/resources/src/search/`. Wire details,
sources and live checks per store: [SEARCH-STORES.md](SEARCH-STORES.md).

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
      "source": { "document_id": "public-guide", "title": "Public guide", "uri": "handbook/public", "chunk": 0 },
      "score": 0.81,
      "metadata": { "year": 2023 }
    }
  ],
  "trace": { "tier": "vector", "adapter": "qdrant", "score_order": "higher_is_better",
             "visibility": "filtered_before_ranking", "k_requested": 5, "k_returned": 1 },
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

Grants: `search.query` app and user grants on the vector resource, app and user corpus grants,
and, on the vector tier only, `model.embed` grants on the corpus's embedding resource. Restricted
documents need a user document grant. Admission order and refusals match the other paid routes: an unknown top-level key is
`422 unsupported_option` at its pointer, an empty or over-long `corpus`, or a bad `query` or
`k`, is `422 validation_failed`, a corpus without app and user corpus grants is `403 forbidden`,
an unknown one is `404 not_found`, and an embedding resource whose model, version or dimension
differ from the corpus's is `422 unsupported_capability` before anything is reserved. A store that fails after the embedding
was charged is `502 upstream_failed`; the embedding stays settled. A store credential that cannot
be read is `503 unavailable`.

### The original route

`POST /_mw/api/v1/vector/{resource}/search` keeps its body (`{corpus, query, k, filters:
{documents}}`), its answer (`{corpus, matches: [{document_id, title, source_ref, chunk, text,
score}], usage, request_id}`) and its `vector.search` grants, on pgvector resources only. It runs
the same code as `search.query`, and `filters.documents` takes the filter language's caps (at most
64 ids of at most 256 characters each). A store resource answers it with
`422 unsupported_capability`. A legacy `vector.search` request retried across the migration with the
same `Idempotency-Key` answers `409 idempotency_conflict`; retry it with a new key. Migration
`2005_search_query.sql` added a `search.query` grant beside every `vector.search` grant made
before it; later grants are separate.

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

Restricted documents are filtered inside the store query, before ranking, never afterwards. On
pgvector the SQL `WHERE` keeps `visibility = 'corpus'` documents and the user's granted ids; each
store's form is in [SEARCH-STORES.md](SEARCH-STORES.md). OpenSearch filters during the search only
on the `faiss` and `lucene` engines. On another engine no filter runs in the store, and app
metadata terms would go unapplied, so use only `faiss` or `lucene` indexes.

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
- Weaviate, Milvus, Pinecone and Redis take field names without `.`. Redis reserves
  `__mw_distance`.
- `embedding_*` and `dimension` record how the store's vectors were made. Every search checks
  them against the embedding resource before it reserves anything.
- `fields`: payload keys for the document id (what document grants name), text, title and
  source. Chroma takes no `text`: its stored document is the text. Dotted names follow
  [SEARCH-STORES.md](SEARCH-STORES.md), "Dotted field names"; display fields (text, title,
  source, metadata) read the flat key first, then the nested one.
- `visibility`: `{"field": {"name", "public"}}` (a document whose field equals `public` is
  corpus-visible; any other needs a document grant), or `"all_corpus"` (every document in the
  collection is visible to anyone with the corpus grants; document grants have no effect).
- `metadata`: the fields apps may filter on and receive, with their types. Nothing else in the
  payload is requested or returned, except on Pinecone, whose `/query` returns all of a record's
  metadata: the middleware reads the mapped fields and drops the rest, but the rest crosses the
  network to the middleware.
- `fixed_filter`: operator terms ANDed onto every search of the corpus (a tenant, say), under the
  same rules as app terms, and checked again on every returned hit.

The store must index the visibility and id fields for exact matches, and dotted field names are
read the way each store reads them ([SEARCH-STORES.md](SEARCH-STORES.md)). The middleware does not
ingest into stores: operators load collections with the store's own tools.
`GET /api/v1/admin/resources/{id}/corpora` lists a store resource's mapping (without counts); the
server's `load-corpus` command refuses a store resource.

Saving checks the mapping, that the connection exists and is a search connection, and the rules
that depend on its protocol. Corpus ids are 1-64 letters, digits, `-` or `_`.

## Runtime pgvector ingestion

A pgvector resource may optionally declare `writer_database_url`, a secret reference
(`env:KUROKEEP_*`, legacy `env:KUROGATE_*` / `env:MW_*` aliases, or `file:/path`) to a writable PostgreSQL role for the
resource's vector schema. Search and listing routes never use `writer_database_url`; they always run on the read-only `database_url`.
`writer_database_url` is checked under the same secret scope and reserved-secret rules as
`database_url`, is refused on store resources, and is returned only as `{ref, set}`. Mutable
pgvector resources must use the primary database for `database_url` (not a streaming read replica)
and exclusively own their `(database, schema)` across resource IDs so visibility restrictions and
deletions take effect immediately with no stale cross-resource grants.

Operators manage documents in pgvector corpora through three admin endpoints:

- `GET /api/v1/admin/resources/{id}/documents?corpus={corpus}&limit={n}&cursor={doc}` lists
  documents and chunk counts (`{items, next_cursor}`) via the read pool.
- `POST /api/v1/admin/resources/{id}/documents` pre-flights writer connectivity and table write
  privileges before spending tokens, chunks the document text deterministically, embeds all chunks
  through the accounted `model.embed` pipeline charged to the named `app_id` (requiring normal app
  and operator `model.embed` grants and budget), and upserts the corpus, document and chunks
  atomically. Supply an `Idempotency-Key` header for retry safety.
- `DELETE /api/v1/admin/resources/{id}/documents/{corpus}/{document_id}` deletes the document (and
  cascaded chunks) through `writer_database_url` and removes matching rows from `document_grants`.

## Capability matrix

Search resources carry a `search.query` entry, in `GET /_mw/api/v1/app` (when `search.query` is
granted) and at `GET /api/v1/admin/resources/{id}/capabilities`: the body options with their
bounds, `tier`, `adapter`, the filter ops per field type and `max_in_values`
(`crates/resources/src/search/view.rs`, and the OpenAPI documents).

## Managed retrieval and limits

Azure AI Search, Bedrock Knowledge Bases and Vertex AI Search return the same result shape with
`trace.tier: "managed"`, reviewed per-query pricing and no embedding resource
([SEARCH-MANAGED.md](SEARCH-MANAGED.md)). MongoDB Atlas Vector Search is deferred
([SEARCH-STORES.md](SEARCH-STORES.md)). Milvus needs 3.0 or later for filtered searches; 2.6 is
expected to fail them with `502`, not verified live. Keyword and hybrid search on the self-hosted
stores, reranking, vendor passthrough options, ingestion into stores, OpenSearch with AWS SigV4,
Weaviate GraphQL, Redis JSON indexes and custom CA bundles for Redis TLS are not offered.
