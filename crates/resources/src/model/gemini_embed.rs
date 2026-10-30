//! Gemini embeddings. The Gemini API takes one `models/{model}:batchEmbedContents` request with
//! `embedContentConfig.outputDimensionality` per input and answers `embeddings[].values` in input
//! order with `usageMetadata.promptTokenCount`. Vertex AI's `:predict` takes one input per request
//! for `gemini-embedding-001`, so each input is its own request, with
//! `parameters.outputDimensionality`, answered by `predictions[0].embeddings.values` and
//! `statistics.token_count`. The purpose goes out as the task type, `RETRIEVAL_DOCUMENT` or
//! `RETRIEVAL_QUERY`: `embedContentConfig.taskType` on the Gemini API (the request-level
//! `taskType` is deprecated) and `instances[].task_type` on Vertex AI.
//!
//! Charge evidence: only a connect or build failure on the first request is `not_sent`. Once one
//! request has been sent, any later failure is ambiguous, because earlier inputs were charged.

use serde_json::{Value, json};

use super::{
    EmbedPurpose, EmbedRequest, EmbedResult, ProviderError, auth, embed_cap, gemini::Gemini, read_capped,
};

fn task_type(p: EmbedPurpose) -> &'static str {
    match p {
        EmbedPurpose::Document => "RETRIEVAL_DOCUMENT",
        EmbedPurpose::Query => "RETRIEVAL_QUERY",
    }
}

pub async fn embed(g: &Gemini, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
    if g.vertex {
        return vertex(g, req).await;
    }
    let requests: Vec<Value> = req
        .inputs
        .iter()
        .map(|text| {
            json!({
                "model": format!("models/{}", req.model),
                "content": { "parts": [{ "text": text }] },
                "embedContentConfig": {
                    "outputDimensionality": req.dimensions,
                    "taskType": task_type(req.purpose),
                },
            })
        })
        .collect();
    let url = g.url(&req.model, "batchEmbedContents")?;
    let builder = auth::post(&g.http, &url, g.auth.as_ref(), &json!({ "requests": requests }))?;
    let resp = auth::send(builder).await?;
    let body = read_capped(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
    let v: Value =
        serde_json::from_slice(&body).map_err(|_| ProviderError::ambiguous("invalid provider embed body"))?;
    let vectors = v["embeddings"]
        .as_array()
        .ok_or_else(|| ProviderError::ambiguous("provider embed without data"))?
        .iter()
        .map(|e| values(&e["values"], req.dimensions))
        .collect::<Result<Vec<_>, _>>()?;
    if vectors.len() != req.inputs.len() {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    let input_tokens = super::sse::count(&v["usageMetadata"]["promptTokenCount"])
        .ok_or_else(|| ProviderError::ambiguous("provider embed without usage"))?;
    Ok(EmbedResult {
        vectors,
        input_tokens,
        native: super::Native::counts(&v["usageMetadata"], &["promptTokenCount"]).unwrap_or_default(),
    })
}

async fn vertex(g: &Gemini, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
    let url = g.url(&req.model, "predict")?;
    let mut vectors = Vec::with_capacity(req.inputs.len());
    let mut input_tokens = 0i64;
    for (i, text) in req.inputs.iter().enumerate() {
        let body = json!({
            "instances": [{ "content": text, "task_type": task_type(req.purpose) }],
            "parameters": { "outputDimensionality": req.dimensions },
        });
        let sent = async {
            let builder = auth::post(&g.http, &url, g.auth.as_ref(), &body)?;
            let resp = auth::send(builder).await?;
            read_capped(resp, embed_cap(1, req.dimensions)).await
        }
        .await;
        let body = sent.map_err(|e| {
            if i > 0 && e.no_charge_proof {
                ProviderError::ambiguous("provider failed after earlier inputs were sent")
            } else {
                e
            }
        })?;
        let v: Value = serde_json::from_slice(&body)
            .map_err(|_| ProviderError::ambiguous("invalid provider embed body"))?;
        let e = &v["predictions"][0]["embeddings"];
        if v["predictions"].as_array().map(Vec::len) != Some(1) {
            return Err(ProviderError::ambiguous("provider embed shape mismatch"));
        }
        vectors.push(values(&e["values"], req.dimensions)?);
        let tokens = super::sse::count(&e["statistics"]["token_count"])
            .ok_or_else(|| ProviderError::ambiguous("provider embed without usage"))?;
        input_tokens = input_tokens.saturating_add(tokens);
    }
    Ok(EmbedResult {
        vectors,
        input_tokens,
        native: super::Native::default(),
    })
}

/// One vector of exactly `dims` floats; a server that ignored the dimension fails here.
fn values(v: &Value, dims: u32) -> Result<Vec<f32>, ProviderError> {
    let vector: Vec<f32> = serde_json::from_value(v.clone())
        .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
    if vector.len() != dims as usize {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    Ok(vector)
}
