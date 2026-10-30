# Search: the `search.query` contract

One operation searches every store, so "answer with sources" works the same on any of them.
Round 5a ships the vector tier: the middleware embeds the query (an accounted `model.embed`) and the
store ranks. Stores: pgvector (the middleware's own), Qdrant, OpenSearch k-NN, Elasticsearch kNN and
Chroma. Code: `crates/resources/src/search/` (`mod.rs` routes and flow, `filter.rs`, `config.rs`
corpus mapping, `store.rs`, `qdrant.rs`, `elastic.rs`, `chroma.rs`, `pgvector.rs`, `view.rs`).
Wire details and sources per store: [ADAPTERS.md](ADAPTERS.md), "Vector stores".

## Route and body

`POST /_mw/api/v1/search/{resource}/query` with an `Idempotency-Key` (the query embedding is paid):

```json
{ "corpus": "handbook", "query": "visitor hours", "k": 5,
  "filter": [{ "field": "year", "op": "gte", "value": 2020 },
             { "field": "document_id", "op": "in", "value": ["public-guide", "maps"] }] }
```

Answer:

```json
{
  "request_id": "…", "corpus": "handbook",
  "results": [{
    "text": "Trail maps and visitor hours…",
    "source": { "document_id": "public-guide", "title": "Public guide", "uri": "handbook/public", "chunk": 0 },
    "score": 0.81,
    "metadata": { "year": 2023 }
  }],
  "trace": { "tier": "vector", "adapter": "qdrant", "score_order": "higher_is_better",
             "visibility": "filtered_before_ranking", "k_requested": 5, "k_returned": 1 },
  "usage": { "state": "settled", "input_tokens": 3, "…": "…" }
}
```

- Results come in the store's order. Scores are the store's own (pgvector `1 - cosine distance`,
  OpenSearch and Elasticsearch `_score`, Qdrant `score`, Chroma distance) and are never converted.
  `trace.score_order` says which way they point (`unknown` for a Qdrant corpus without `metric`).
  Rank by position, not by comparing scores across resources.
- `source.chunk` is pgvector's chunk number; stores keep chunks as records, so it is `null`.
- `metadata` holds only the fields the corpus declares, and only string, number and boolean values.
- `k_returned` below `k_requested` is normal: filters and visibility can leave fewer matches.
- `trace.visibility` is `all_corpus` for a store corpus mapped that way (below).

Grants: `search.query` app and user grants on the vector resource, app and user corpus grants, and
`model.embed` grants on the corpus's embedding resource. Restricted documents need a user document
grant. Admission order and refusals match the other paid routes: an unknown top-level key is
`422 unsupported_option` at its pointer, a bad `corpus`, `query` or `k` is `422 validation_failed`,
and an embedding resource whose model, version or dimension differ from the corpus's is
`422 unsupported_capability` before anything is reserved. A store that fails after the embedding
was charged is `502 upstream_failed`; the embedding stays settled.

### The original route

`POST /_mw/api/v1/vector/{resource}/search` keeps its body (`{corpus, query, k, filters:
{documents}}`), its answer (`{corpus, matches: [{document_id, title, source_ref, chunk, text,
score}], usage}`) and its `vector.search` grants, on pgvector resources only. It runs the same code
as `search.query`. A store resource answers it with `422 unsupported_capability`. Existing apps
need no change.

Migration `2005_search_query.sql` adds `search.query` to the stored capabilities of every
existing pgvector revision (admission checks them), and a `search.query` grant beside every
existing `vector.search` app and user grant (same app or person and resource; additive, `ON CONFLICT DO
NOTHING`; the `vector.search` rows are never changed or deleted), so everyone who could search
can call the new route. Corpus and document grants are keyed by resource and need nothing. Grants
made after the migration are separate: grant `search.query` for the new route. The local demo seed
grants both on `docs-vector`, and the end-to-end checks call both routes.

## Filters

A list of terms, ANDed. Each names a field the corpus declares, an op and a value:

| Field type | Ops | Value |
| --- | --- | --- |
| `string` | `eq`, `in` | a string of 1-256 characters; `in`: a list of 1-64 |
| `number` | `eq`, `in`, `gt`, `gte`, `lt`, `lte` | a JSON number; `in`: a list of 1-64 |
| `bool` | `eq` | `true` or `false` |

Every corpus declares `document_id` (string). A store corpus adds its declared `metadata` fields;
pgvector has `document_id` only. At most 16 terms. No `ne`, `nin`, `not`, `or`, `exists`, prefix
or contains: stores disagree on how they treat missing keys (Chroma's `$nin` matches them), so
they are left out. Refusals: an undeclared field is `unsupported_option` at `/filter/{i}/field`,
an op the field's type does not take is `unsupported_option` at `/filter/{i}/op`, and a value of
the wrong type is `validation_failed` at `/filter/{i}/value`. `GET /_mw/api/v1/app` lists each
corpus's fields as `filters: {name: {type, ops}}`.

Values always travel as data: JSON values in the store's filter object, or bound parameters for
pgvector. Field names come from the operator's mapping, never from the request.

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

A user with no document grants sends the public match alone. Every store hit is checked on its
returned payload: a hit that is neither public nor granted, or that fails the operator's fixed
filter or the app's `document_id` terms (exact match; numbers compare as numbers; a missing or
array value fails), means the store ignored a filter. The search fails with `502 upstream_failed`
and nothing is returned. The check applies to `all_corpus` corpora too. Fixed-filter fields are
declared metadata, so they are always requested; a fixed-filter field must hold a single value. A user with more than 1,024 document grants on one store corpus is
refused (`503`), since the ids travel in the request.

## Corpus mapping (store resources)

A vector resource takes either the pgvector form (`database_url`, `schema`) or the store form:

```json
{
  "connection": "qdrant-main",
  "max_matches": 20,
  "corpora": [{
    "id": "handbook", "title": "Field handbook",
    "collection": "handbook-v3",
    "vector_field": "embedding",
    "metric": "cosine",
    "embedding_resource": "embed-small", "embedding_model": "text-embedding-3-small",
    "model_version": "1", "dimension": 1536,
    "fields": { "document": "doc_id", "text": "body", "title": "title", "source": "url" },
    "visibility": { "field": { "name": "visibility", "public": "corpus" } },
    "metadata": [{ "name": "year", "type": "number" }, { "name": "team", "type": "string" }],
    "fixed_filter": [{ "field": "team", "op": "eq", "value": "field" }]
  }]
}
```

- `collection`: the Qdrant collection, the OpenSearch or Elasticsearch index (one name: no
  wildcard or comma), or the Chroma collection id (a UUID). Chroma also takes `tenant` and
  `database` (default `default_tenant` and `default_database`).
- `vector_field`: required on OpenSearch and Elasticsearch; Qdrant's named vector (optional);
  not taken by Chroma. `metric` is Qdrant's collection distance (`cosine`, `dot`, `euclid`,
  `manhattan`) and sets `score_order`.
- `embedding_*` and `dimension` record how the store's vectors were made. Every search checks
  them against the embedding resource before it reserves anything.
- `fields`: payload keys for the document id (what document grants name), text, title and
  source. Chroma takes no `text`: its stored document is the text. A dot reaches a nested key.
- `visibility`: `{"field": {"name", "public"}}` (a document whose field equals `public` is
  corpus-visible; any other needs a document grant), or `"all_corpus"` (every document in the
  collection is visible to anyone with the corpus grants; document grants have no effect).
- `metadata`: the fields apps may filter on and receive, with their types. Nothing else in the
  payload is requested or returned.
- `fixed_filter`: operator terms ANDed onto every search of the corpus (a tenant, say), under the
  same rules as app terms, and checked again on every returned hit.

The store must index the visibility and id fields for exact matches (Qdrant `keyword` payload
index, OpenSearch and Elasticsearch `keyword` fields); a `text` field is analyzed and would not
match exactly. The middleware does not ingest into stores: operators load collections with the
store's own tools. `GET /api/v1/admin/resources/{id}/corpora` lists a store resource's mapping
(without counts); the server's `load-corpus` command refuses a store resource.

Saving checks the mapping, that the connection exists and is a search connection, and the rules
that depend on its protocol. Corpus ids are 1-64 letters, digits, `-` or `_`.

## Capability matrix

Search resources carry a `search.query` entry, in `GET /_mw/api/v1/app` (when `search.query` is
granted) and at `GET /api/v1/admin/resources/{id}/capabilities`:

```json
{ "search.query": {
    "options": { "corpus": { "type": "string" }, "query": { "type": "string", "minLength": 1, "maxLength": 32000 },
                 "k": { "type": "integer", "minimum": 1, "maximum": 20 },
                 "filter": { "type": "array", "maxItems": 16, "items": { "required": ["field", "op", "value"] } } },
    "tier": "vector", "adapter": "qdrant",
    "filter_ops": { "string": ["eq", "in"], "number": ["eq", "in", "gt", "gte", "lt", "lte"], "bool": ["eq"] },
    "max_in_values": 64 } }
```

## Not in 5a

Managed retrieval (Azure AI Search, Bedrock Knowledge Bases, Vertex AI Search) is round 5c; it will
answer the same shape with `trace.tier: "managed"`. Weaviate, Milvus, Pinecone, Redis and MongoDB
Atlas are round 5b. Hybrid and keyword search, reranking, vendor passthrough options, ingestion into
stores, and OpenSearch with AWS SigV4 are not offered.
