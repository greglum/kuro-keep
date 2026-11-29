//! Offline corpus loader (no ingestion UI). Reads a `.json` corpus (`{..header, documents}`)
//! or `.jsonl` (header line, then one document per line). Chunks carry precomputed
//! `embedding`s, or are embedded through the deterministic `http_fixture` provider. Paid
//! providers need precomputed embeddings so loading never spends outside the ledger.

use std::path::Path;

use kernel::{Kernel, secret::SecretRef};
use serde::Deserialize;
use sqlx::postgres::PgPoolOptions;

use crate::{
    config::{ProviderKind, ResourceConfig, is_ident, load_revision, model_timeout},
    model::{EmbedPurpose, EmbedRequest, Provider, Wire},
    search::pgvector::vector_literal,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    corpus: String,
    title: String,
    embedding_resource: String,
    #[serde(default)]
    documents: Vec<Document>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    id: String,
    title: String,
    source_ref: String,
    visibility: String,
    chunks: Vec<Chunk>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    text: String,
    embedding: Option<Vec<f32>>,
}

fn read_spec(path: &Path) -> Result<Header, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read corpus: {e}"))?;
    if path.extension().is_some_and(|e| e == "jsonl") {
        let mut lines = text.lines().filter(|l| !l.trim().is_empty());
        let first = lines.next().ok_or("corpus file is empty")?;
        let mut header: Header = serde_json::from_str(first).map_err(|e| format!("corpus header: {e}"))?;
        for (n, line) in lines.enumerate() {
            header
                .documents
                .push(serde_json::from_str(line).map_err(|e| format!("document line {}: {e}", n + 2))?);
        }
        Ok(header)
    } else {
        serde_json::from_str(&text).map_err(|e| format!("corpus: {e}"))
    }
}

async fn current(kernel: &Kernel, id: &str) -> Result<ResourceConfig, String> {
    let mut conn = kernel.db.acquire().await.map_err(|e| e.to_string())?;
    let rev: i32 = sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("resource {id} does not exist"))?;
    let (_, cfg, _) = load_revision(&mut conn, id, rev)
        .await
        .map_err(|_| format!("resource {id} config unreadable"))?;
    Ok(cfg)
}

/// Load (or replace) one corpus into a vector resource's store, using `writer` (a secret
/// reference to a role that can write the store schema). Returns a one-line summary.
pub async fn load_corpus(
    kernel: &Kernel,
    resource: &str,
    spec_path: &Path,
    writer: &SecretRef,
) -> Result<String, String> {
    let ResourceConfig::Vector(vcfg) = current(kernel, resource).await? else {
        return Err(format!("{resource} is not a vector resource"));
    };
    let Some((_, schema)) = vcfg.pgvector() else {
        return Err(format!(
            "{resource} is a vector store reached through a connection; load its collections with the store's own tools"
        ));
    };
    let schema = schema.to_owned();
    let mut spec = read_spec(spec_path)?;
    let corpus_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !corpus_ok(&spec.corpus) || spec.documents.is_empty() {
        return Err("corpus id must be 1-64 URL-safe characters with at least one document".into());
    }
    let ResourceConfig::Model(model) = current(kernel, &spec.embedding_resource).await? else {
        return Err(format!("{} is not a model resource", spec.embedding_resource));
    };
    let embed = model
        .embed
        .clone()
        .ok_or("the embedding resource has no embed model")?;
    let dim = embed.dimensions as usize;

    let missing: Vec<(usize, usize)> = spec
        .documents
        .iter()
        .enumerate()
        .flat_map(|(d, doc)| {
            doc.chunks
                .iter()
                .enumerate()
                .filter(|(_, c)| c.embedding.is_none())
                .map(move |(c, _)| (d, c))
        })
        .collect();
    if !missing.is_empty() {
        // Only the inline fixture: a connection may reach a paid provider outside the ledger.
        let (Some(ProviderKind::HttpFixture), Some(endpoint)) = (model.provider, model.endpoint.clone())
        else {
            return Err(
                "chunks without embeddings can only be embedded by an inline http_fixture provider".into(),
            );
        };
        if !kernel.config.dev_fixture_providers {
            return Err(crate::connection::FIXTURE_RULE.into());
        }
        let wire = Wire::Fixture { endpoint };
        let provider = Provider::build(
            &wire,
            model_timeout(kernel, &model),
            &kernel.config.connection_secrets_dir,
        )
        .await
        .map_err(|_| "cannot build the fixture client")?;
        for batch in missing.chunks(32) {
            let inputs = batch
                .iter()
                .map(|(d, c)| spec.documents[*d].chunks[*c].text.clone())
                .collect();
            let req = EmbedRequest {
                model: embed.model.clone(),
                inputs,
                dimensions: embed.dimensions,
                request_hash: format!("loader:{}", spec.corpus),
                purpose: EmbedPurpose::Document,
                trace: None,
            };
            let out = provider
                .embed(req)
                .await
                .map_err(|_| "the fixture embedding call failed")?;
            for ((d, c), v) in batch.iter().zip(out.vectors) {
                spec.documents[*d].chunks[*c].embedding = Some(v);
            }
        }
    }

    let url = writer.resolve_blocking_pool().await.map_err(|e| e.to_string())?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(url.expose())
        .await
        .map_err(|_| "cannot connect with the corpus writer reference".to_string())?;
    let s = &schema;
    if !is_ident(s) {
        return Err("invalid schema".into());
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let q = |sql: String| sqlx::query(sqlx::AssertSqlSafe(sql));
    q(format!("DELETE FROM {s}.corpora WHERE id = $1"))
        .bind(&spec.corpus)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    q(format!(
        "INSERT INTO {s}.corpora (id, title, embedding_resource, embedding_model, model_version, dimension)
         VALUES ($1, $2, $3, $4, $5, $6)"
    ))
    .bind(&spec.corpus)
    .bind(&spec.title)
    .bind(&spec.embedding_resource)
    .bind(&embed.model)
    .bind(&embed.version)
    .bind(i32::try_from(embed.dimensions).map_err(|e| e.to_string())?)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut chunks = 0usize;
    for doc in &spec.documents {
        if !matches!(doc.visibility.as_str(), "corpus" | "restricted") {
            return Err(format!(
                "document {} visibility must be corpus or restricted",
                doc.id
            ));
        }
        q(format!(
            "INSERT INTO {s}.documents (corpus_id, id, title, source_ref, visibility) VALUES ($1, $2, $3, $4, $5)"
        ))
        .bind(&spec.corpus)
        .bind(&doc.id)
        .bind(&doc.title)
        .bind(&doc.source_ref)
        .bind(&doc.visibility)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        for (ord, chunk) in doc.chunks.iter().enumerate() {
            let v = chunk.embedding.as_deref().unwrap_or_default();
            if v.len() != dim {
                return Err(format!(
                    "document {} chunk {ord} has dimension {} not {dim}",
                    doc.id,
                    v.len()
                ));
            }
            q(format!(
                "INSERT INTO {s}.chunks (corpus_id, document_id, ord, content, embedding)
                 VALUES ($1, $2, $3, $4, $5::vector)"
            ))
            .bind(&spec.corpus)
            .bind(&doc.id)
            .bind(i32::try_from(ord).unwrap_or(i32::MAX))
            .bind(&chunk.text)
            .bind(vector_literal(v))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            chunks += 1;
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    pool.close().await;
    Ok(format!(
        "loaded corpus {} into {resource}: {} documents, {chunks} chunks, {} {} dim {dim}",
        spec.corpus,
        spec.documents.len(),
        embed.model,
        embed.version
    ))
}
