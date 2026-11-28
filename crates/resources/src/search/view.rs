//! What apps and operators see of a search resource: the `search.query` entry of its capability
//! matrix, and each corpus with the filter fields it declares. Never a store field name beyond
//! the declared metadata, a collection, an endpoint or a credential.

use std::collections::HashMap;

use kernel::config::Limits;
use serde_json::{Map, Value, json};

use super::{config, filter::Kind, managed, pgvector};
use crate::{
    config::{ResourceConfig, VectorConfig},
    connection::Protocol,
    state::{Client, State},
};

/// The adapter name in traces and the matrix.
pub fn adapter(p: Protocol) -> &'static str {
    match p {
        Protocol::Qdrant => "qdrant",
        Protocol::Opensearch => "opensearch",
        Protocol::Elasticsearch => "elasticsearch",
        Protocol::Chroma => "chroma",
        Protocol::Weaviate => "weaviate",
        Protocol::Milvus => "milvus",
        Protocol::Pinecone => "pinecone",
        Protocol::Redis => "redis",
        Protocol::AzureAiSearch => "azure_ai_search",
        Protocol::BedrockKb => "bedrock_kb",
        Protocol::VertexAiSearch => "vertex_ai_search",
        _ => "unknown",
    }
}

fn ops(kind: Kind) -> Vec<&'static str> {
    kind.ops().iter().map(|o| o.as_str()).collect()
}

/// `{field: {type, ops}}` for one corpus's filters.
fn filters(fields: &[(String, Kind)]) -> Value {
    let mut out = Map::new();
    for (name, kind) in fields {
        out.insert(name.clone(), json!({ "type": kind, "ops": ops(*kind) }));
    }
    Value::Object(out)
}

/// The filter fields of a corpus: `document_id` alone on pgvector, plus declared metadata on a store.
fn corpus_filters(cfg: &VectorConfig, corpus: &str) -> Value {
    let declared = match cfg.corpora.iter().find(|c| c.id == corpus) {
        Some(c) => config::declared(c),
        None => pgvector::declared(),
    };
    filters(&declared.into_iter().map(|d| (d.name, d.kind)).collect::<Vec<_>>())
}

/// The `search.query` matrix entry (`protocol`: the connection's, `None` on pgvector). Managed
/// services cap `k` at [`managed::MAX_K`] and may cap the query.
pub fn matrix(cfg: &VectorConfig, protocol: Option<Protocol>, limits: &Limits) -> Value {
    let adapter = protocol.map_or("pgvector", adapter);
    let managed = protocol.filter(|p| p.is_managed());
    let mut max_k = cfg
        .max_matches
        .unwrap_or(limits.vector_max_matches)
        .min(limits.vector_max_matches);
    let mut max_query = limits.model_max_input_chars;
    if let Some(p) = managed {
        max_k = max_k.min(managed::MAX_K);
        max_query = managed::max_query_chars(p).map_or(max_query, |m| m.min(max_query));
    }
    json!({
        "search.query": {
            "options": {
                "corpus": { "type": "string" },
                "query": { "type": "string", "minLength": 1, "maxLength": max_query },
                "k": { "type": "integer", "minimum": 1, "maximum": max_k },
                "filter": { "type": "array", "maxItems": super::filter::MAX_TERMS,
                            "items": { "required": ["field", "op", "value"] } },
            },
            "tier": if managed.is_some() { "managed" } else { "vector" },
            "adapter": adapter,
            "filter_ops": { "string": ops(Kind::String), "number": ops(Kind::Number),
                            "integer": ops(Kind::Integer), "bool": ops(Kind::Bool) },
            "max_in_values": super::filter::MAX_IN,
        }
    })
}

/// The `granted` corpora as an app sees them: `{id, name, filters}`. pgvector titles come from
/// the store (an unreachable store degrades to ids); a store corpus's title is in the mapping.
pub async fn corpora(
    state: &State,
    resource: &str,
    revision: i32,
    config: &ResourceConfig,
    granted: &[String],
) -> Vec<Value> {
    let ResourceConfig::Vector(v) = config else {
        return vec![];
    };
    let mut titles: HashMap<String, String> = v
        .corpora
        .iter()
        .map(|c| (c.id.clone(), c.title.clone()))
        .collect();
    if let Some((_, schema)) = v.pgvector()
        && let Ok(Client::Pool(pool)) = state.client(resource, revision, config).await
        && let Ok((sys_id, db_name, in_recovery, found)) =
            pgvector::corpus_titles(&pool, schema, granted).await
        && crate::ingest::guard::check_store_identity_readable(
            &state.kernel.db,
            sys_id,
            &db_name,
            in_recovery,
            schema,
            resource,
        )
        .await
        .is_ok()
    {
        titles.extend(found);
    }
    granted
        .iter()
        .map(|c| {
            let name = titles.get(c).cloned().unwrap_or_else(|| c.clone());
            json!({ "id": c, "name": name, "filters": corpus_filters(v, c) })
        })
        .collect()
}

/// A store resource's corpora for the operator: the mapping without counts (the store owns its
/// documents; ingestion is outside the middleware for stores).
pub fn store_corpora(v: &VectorConfig) -> Vec<Value> {
    v.corpora
        .iter()
        .map(|c| {
            json!({ "id": c.id, "title": c.title, "embedding_resource": c.embedding_resource,
                    "embedding_model": c.embedding_model, "model_version": c.model_version,
                    "dimension": c.dimension, "collection": c.collection, "filters": corpus_filters(v, &c.id) })
        })
        .collect()
}
