use super::{PINECONE_DEFAULT, names};
use crate::config::VectorConfig;

/// Save rules that depend on the connection's protocol.
pub fn check_for(c: &VectorConfig, protocol: crate::connection::Protocol) -> Result<(), String> {
    use crate::connection::Protocol as P;
    if protocol.is_managed() {
        return super::super::managed::check_for(c, protocol);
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
        if protocol == P::Redis && names(corpus).any(|n| n == super::super::redis::SCORE) {
            return Err(format!(
                "corpus {id:?}: {} is reserved",
                super::super::redis::SCORE
            ));
        }
    }
    Ok(())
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

/// The hyphenated UUID form only (36 characters), as Chroma names collections.
fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}
