//! How a corpus maps onto a vector store reached through a search connection. The operator names
//! the collection or index, the payload fields that hold the document id, text, title and source,
//! the metadata fields apps may filter on and see, how document visibility is stored, and an
//! optional fixed filter. Every field name here is operator-set and checked on save; requests
//! never name a store field, a collection or an endpoint. Contract: docs/SEARCH.md.

use serde::{Deserialize, Serialize};

use super::filter::{Kind, Term};
use crate::config::{VectorConfig, is_ident};
use kernel::id::is_valid_id;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreCorpus {
    /// The corpus id apps send and corpus grants name.
    pub id: String,
    pub title: String,
    /// Qdrant, Weaviate or Milvus collection, OpenSearch, Elasticsearch, Redis or Azure AI Search
    /// index, Chroma collection id (UUID), Pinecone namespace, Bedrock knowledge base id, Vertex AI
    /// Search serving config id.
    pub collection: String,
    /// Chroma: the tenant and database in the collection's path (Chroma's defaults when unset).
    /// Weaviate: the tenant of a multi-tenant collection. Milvus: the database (`dbName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The vector field (OpenSearch, Elasticsearch, Milvus, Redis: required) or named vector
    /// (Qdrant, Weaviate: optional). Pinecone and Chroma take none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_field: Option<String>,
    /// Qdrant, Milvus, Pinecone: the collection's metric, which sets the score direction in the
    /// trace (`dot` is Milvus `IP` and Pinecone `dotproduct`; `euclid` is `L2` and `euclidean`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<Metric>,
    /// Vector stores: the embedding resource that embeds queries, and the model, version and
    /// dimension the store's vectors were made with; a mismatch refuses the search before
    /// anything is sent. Managed services embed (or not) themselves and take none of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<u32>,
    /// Bedrock Knowledge Bases: `custom` (the default; `vectorSearchConfiguration`) or `managed`
    /// (a fully managed knowledge base; `managedSearchConfiguration`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge_base: Option<super::managed::KnowledgeBase>,
    pub fields: Fields,
    pub visibility: Visibility,
    /// Metadata fields apps may filter on and receive. Nothing else in the payload is returned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<MetaField>,
    /// An operator filter ANDed onto every search of this corpus (a tenant or source, say).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed_filter: Vec<Term>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    /// The payload field holding the document id (the unit document grants name).
    pub document: String,
    /// The chunk text. Chroma returns its stored document instead, so it takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Where restricted documents are marked. `all_corpus`: every document in the collection is
/// visible to anyone with the corpus grants, and document grants have no effect. `field`: a
/// document whose `name` field equals `public` is corpus-visible; any other needs a document
/// grant, enforced in the store query before ranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Visibility {
    AllCorpus,
    Field { name: String, public: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetaField {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Cosine,
    Dot,
    Euclid,
    Manhattan,
}

/// The most corpora one vector resource maps, and metadata fields one corpus declares.
const MAX_CORPORA: usize = 64;
const MAX_FIELDS: usize = 32;

/// A store field name: `^[A-Za-z_][A-Za-z0-9_.]{0,63}$`. What a dot means depends on the store
/// (`hit_check::Keys`); `check_for` refuses it where the store takes flat names.
pub fn is_field(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && s.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && !s.contains("..")
        && !s.ends_with('.')
}

/// A collection, index, tenant or database name: one URL path segment of letters, digits, `.`,
/// `_` and `-`, starting with a letter or digit. No wildcard, comma or `_all`, so it names one
/// collection or index.
fn is_segment(s: &str) -> bool {
    !s.contains(':') && is_index_name(s)
}

/// [`is_segment`] that also takes `:`, common in Redis index names. The generic save rule; `:` is
/// then refused on every protocol but Redis, whose `FT.SEARCH` takes the index as its own
/// argument, never in a URL (`check_for`).
fn is_index_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && s.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
}

/// The hyphenated UUID form only (36 characters), as Chroma names collections.
fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

/// Pinecone's name for an index's default namespace (Pinecone only, `check_for`).
pub const PINECONE_DEFAULT: &str = "__default__";

/// The corpus id form apps send: 1-64 letters, digits, `-` or `_`.
pub fn is_corpus_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Save rules for a vector resource: one form only; for the store form, every corpus mapping.
/// The protocol-specific rules (`vector_field`, Chroma's text and id) run when the revision is
/// saved against its connection (`check_for`).
pub fn check(c: &VectorConfig) -> Result<(), String> {
    match (&c.database_url, &c.schema, &c.connection) {
        (Some(_), Some(schema), None) if c.corpora.is_empty() => {
            if is_ident(schema) {
                Ok(())
            } else {
                Err("schema must be a lowercase identifier".into())
            }
        }
        (None, None, Some(id)) => {
            if c.writer_database_url.is_some() {
                return Err("writer_database_url applies to pgvector resources only".into());
            }
            if !is_valid_id(id) {
                return Err("connection must be a connection id".into());
            }
            if c.corpora.is_empty() || c.corpora.len() > MAX_CORPORA {
                return Err(format!("a store vector resource maps 1-{MAX_CORPORA} corpora"));
            }
            for (i, corpus) in c.corpora.iter().enumerate() {
                if c.corpora[..i].iter().any(|o| o.id == corpus.id) {
                    return Err(format!("corpus {:?} is mapped twice", corpus.id));
                }
                check_corpus(corpus).map_err(|e| format!("corpora[{i}]: {e}"))?;
            }
            Ok(())
        }
        _ => Err(
            "a vector resource takes database_url and schema (pgvector), or connection and corpora (a vector store)"
                .into(),
        ),
    }
}

fn check_corpus(c: &StoreCorpus) -> Result<(), String> {
    if !is_corpus_id(&c.id) || c.title.is_empty() || c.title.len() > 200 {
        return Err("id must be 1-64 letters, digits, '-' or '_', and title 1-200 characters".into());
    }
    if !is_index_name(&c.collection) && c.collection != PINECONE_DEFAULT {
        return Err(
            "collection must be one name of letters, digits, '.', '_' or '-' (and ':' on Redis)".into(),
        );
    }
    for s in [&c.tenant, &c.database].into_iter().flatten() {
        if !is_segment(s) {
            return Err("tenant and database must be names of letters, digits, '.', '_' or '-'".into());
        }
    }
    // Required on vector stores and refused on managed services (`check_for`).
    if c.embedding_model.as_ref().is_some_and(String::is_empty)
        || c.model_version.as_ref().is_some_and(String::is_empty)
        || c.dimension.is_some_and(|d| !(1..=16_000).contains(&d))
    {
        return Err("embedding_model, model_version and a dimension of 1-16000 are required".into());
    }
    if c.embedding_resource.as_ref().is_some_and(|r| !is_valid_id(r)) {
        return Err("embedding_resource must be a resource id".into());
    }
    if let Visibility::Field { public, .. } = &c.visibility
        && (public.is_empty() || public.len() > 64)
    {
        return Err("visibility.field.public must be 1-64 characters".into());
    }
    for name in names(c) {
        if !is_field(name) {
            return Err(format!(
                "{name:?} is not a field name (letters, digits, '_' and '.')"
            ));
        }
    }
    if c.metadata.len() > MAX_FIELDS {
        return Err(format!("at most {MAX_FIELDS} metadata fields"));
    }
    for (i, m) in c.metadata.iter().enumerate() {
        if m.name == "document_id" || c.metadata[..i].iter().any(|o| o.name == m.name) {
            return Err(format!("metadata field {:?} is reserved or repeated", m.name));
        }
    }
    // The fixed filter follows the same typed rules as an app's filter.
    super::filter::check(&c.fixed_filter, &declared(c), "/fixed_filter").map_err(|e| {
        format!(
            "fixed_filter: {}",
            e.field.as_deref().unwrap_or("").trim_start_matches('/')
        )
    })?;
    Ok(())
}

/// Save rules that depend on the connection's protocol.
pub fn check_for(c: &VectorConfig, protocol: crate::connection::Protocol) -> Result<(), String> {
    use crate::connection::Protocol as P;
    if protocol.is_managed() {
        return super::managed::check_for(c, protocol);
    }
    if c.micros_per_query.is_some() {
        return Err("micros_per_query applies to managed retrieval connections only".into());
    }
    for corpus in &c.corpora {
        let id = &corpus.id;
        let embedding = [
            corpus.embedding_model.is_some(),
            corpus.model_version.is_some(),
            corpus.dimension.is_some(),
            corpus.embedding_resource.is_some(),
        ];
        if embedding.contains(&false) || corpus.knowledge_base.is_some() {
            return Err(format!(
                "corpus {id:?}: a vector store needs embedding_resource, embedding_model, model_version and dimension, and takes no knowledge_base"
            ));
        }
        match protocol {
            P::Opensearch | P::Elasticsearch | P::Milvus | P::Redis if corpus.vector_field.is_none() => {
                return Err(format!("corpus {id:?}: this store needs vector_field"));
            }
            P::Pinecone if corpus.vector_field.is_some() => {
                return Err(format!("corpus {id:?}: Pinecone takes no vector_field"));
            }
            P::Chroma if !is_uuid(&corpus.collection) => {
                return Err(format!("corpus {id:?}: a Chroma collection is its id (a UUID)"));
            }
            P::Chroma if corpus.fields.text.is_some() || corpus.vector_field.is_some() => {
                return Err(format!(
                    "corpus {id:?}: Chroma returns its stored document as the text; omit fields.text and vector_field"
                ));
            }
            P::Chroma => {}
            _ if corpus.fields.text.is_none() => {
                return Err(format!("corpus {id:?}: fields.text is required"));
            }
            _ => {}
        }
        if corpus.collection.contains(':') && protocol != P::Redis {
            return Err(format!("corpus {id:?}: only a Redis index name may contain ':'"));
        }
        if corpus.collection == PINECONE_DEFAULT && protocol != P::Pinecone {
            return Err(format!(
                "corpus {id:?}: {PINECONE_DEFAULT} names Pinecone's default namespace only"
            ));
        }
        if corpus.tenant.is_some() && !matches!(protocol, P::Chroma | P::Weaviate) {
            return Err(format!(
                "corpus {id:?}: tenant applies to Chroma and Weaviate only"
            ));
        }
        if corpus.database.is_some() && !matches!(protocol, P::Chroma | P::Milvus) {
            return Err(format!(
                "corpus {id:?}: database applies to Chroma and Milvus only"
            ));
        }
        if corpus.metric.is_some() && !matches!(protocol, P::Qdrant | P::Milvus | P::Pinecone) {
            return Err(format!(
                "corpus {id:?}: metric applies to Qdrant, Milvus and Pinecone only"
            ));
        }
        // These stores take a flat name: Weaviate's nested filters are a server preview, Milvus
        // reaches JSON keys as `f["k"]`, Pinecone metadata is flat, Redis attributes are aliases.
        let flat = matches!(protocol, P::Weaviate | P::Milvus | P::Pinecone | P::Redis);
        if flat && names(corpus).any(|n| n.contains('.')) {
            return Err(format!("corpus {id:?}: this store takes field names without '.'"));
        }
        if protocol == P::Redis && names(corpus).any(|n| n == super::redis::SCORE) {
            return Err(format!("corpus {id:?}: {} is reserved", super::redis::SCORE));
        }
    }
    Ok(())
}

/// Every store field name a corpus mapping uses.
pub(super) fn names(c: &StoreCorpus) -> impl Iterator<Item = &String> {
    let f = &c.fields;
    let vis = match &c.visibility {
        Visibility::Field { name, .. } => Some(name),
        Visibility::AllCorpus => None,
    };
    [
        Some(&f.document),
        f.text.as_ref(),
        f.title.as_ref(),
        f.source.as_ref(),
        vis,
        c.vector_field.as_ref(),
    ]
    .into_iter()
    .flatten()
    .chain(c.metadata.iter().map(|m| &m.name))
}

/// Check a store vector resource's connection when a revision is saved: it exists, is a vector
/// store, and every corpus mapping fits its protocol. Read `FOR SHARE` like a model resource's.
pub async fn check_connection(
    conn: &mut sqlx::PgConnection,
    c: &VectorConfig,
    id: &str,
) -> Result<(), kernel::ApiError> {
    let sql = format!(
        "SELECT {} FROM connections WHERE id = $1 FOR SHARE",
        crate::connection::COLUMNS
    );
    let row: Option<crate::connection::Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    let bad = kernel::ApiError::validation;
    let row = row.ok_or_else(|| bad(format!("connection {id:?} does not exist")))?;
    if !crate::connection::supports(row.protocol, row.preset, "search.query") {
        return Err(bad(format!("connection {id:?} does not support search.query")));
    }
    check_for(c, row.protocol).map_err(bad)
}

/// The fields a filter may name on this corpus: `document_id` (the id field) and the declared
/// metadata, each with its store key.
pub fn declared(c: &StoreCorpus) -> Vec<super::filter::Declared> {
    let mut out = vec![super::filter::Declared {
        name: "document_id".into(),
        kind: Kind::String,
        key: c.fields.document.clone(),
    }];
    out.extend(c.metadata.iter().map(|m| super::filter::Declared {
        name: m.name.clone(),
        kind: m.kind,
        key: m.name.clone(),
    }));
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn corpus() -> serde_json::Value {
        json!({
            "id": "handbook", "title": "Handbook", "collection": "docs",
            "vector_field": "embedding",
            "embedding_resource": "emb", "embedding_model": "m", "model_version": "1", "dimension": 16,
            "fields": { "document": "doc_id", "text": "body", "title": "title", "source": "url" },
            "visibility": { "field": { "name": "visibility", "public": "corpus" } },
            "metadata": [{ "name": "year", "type": "number" }, { "name": "team", "type": "string" }],
            "fixed_filter": [{ "field": "team", "op": "eq", "value": "field" }],
        })
    }

    fn cfg(corpora: Vec<serde_json::Value>) -> Result<VectorConfig, String> {
        serde_json::from_value(json!({ "connection": "qdrant-local", "corpora": corpora }))
            .map_err(|e| e.to_string())
    }

    #[test]
    fn store_mappings_are_checked_on_save() {
        let ok = cfg(vec![corpus()]).expect("parses");
        check(&ok).expect("valid");
        let mut bad = corpus();
        bad["fields"]["text"] = json!("body; drop");
        assert!(
            check(&cfg(vec![bad]).expect("parses")).is_err(),
            "field names are checked"
        );
        let mut bad = corpus();
        bad["collection"] = json!("docs,secrets");
        assert!(check(&cfg(vec![bad]).expect("parses")).is_err(), "one index only");
        let mut bad = corpus();
        bad["fixed_filter"] = json!([{ "field": "owner", "op": "eq", "value": "x" }]);
        assert!(
            check(&cfg(vec![bad]).expect("parses")).is_err(),
            "fixed filter fields are declared"
        );
        assert!(
            check(&cfg(vec![corpus(), corpus()]).expect("parses")).is_err(),
            "repeated corpus"
        );
        let mixed: VectorConfig = serde_json::from_value(
            json!({ "connection": "qdrant-local", "schema": "vec", "corpora": [corpus()] }),
        )
        .expect("parses");
        assert!(check(&mixed).is_err(), "one form only");
        assert!(check_for(&ok, crate::connection::Protocol::Qdrant).is_ok());
        let mut colon = corpus();
        colon["collection"] = json!("idx:docs");
        let colon = cfg(vec![colon]).expect("parses");
        check(&colon).expect("':' passes the generic rule");
        assert!(check_for(&colon, crate::connection::Protocol::Redis).is_ok());
        assert!(
            check_for(&colon, crate::connection::Protocol::Qdrant).is_err(),
            "':' in a URL path segment is Redis only"
        );
        assert!(
            check_for(&ok, crate::connection::Protocol::Chroma).is_err(),
            "chroma takes a uuid and no text field"
        );
    }
}
