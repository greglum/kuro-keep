//! Vertex AI Search (Discovery Engine): `POST {engine}/servingConfigs/{id}:search` with `query`,
//! `pageSize`, `filter`, `contentSearchSpec.searchResultMode: CHUNKS` (one result per chunk) and
//! `relevanceScoreSpec.returnRelevanceScore`. Answer: `results[]`, each with `chunk.content`,
//! `chunk.relevanceScore` (higher is more relevant) and `chunk.documentMetadata` (`uri`, `title`,
//! `structData`, which the hit check reads). Auth: an OAuth access token as a bearer secret.
//! Vertex AI Search managed retrieval adapter.
//!
//! The filter is an expression string: `field: ANY("a", "b")` for text, `field = n` and the
//! comparisons for numbers, `field = "true"` for booleans, joined with `AND`. Values go through
//! [`literal`], which escapes `\` and `"` (the reference's rule for double-quoted literals) and
//! refuses control characters, which the reference does not cover; field names are
//! operator-checked (letters, digits, `_`).

use serde_json::{Value, json};

use super::{Call, url_with, with_service_source};
use crate::search::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

/// The one dotted field form Vertex corpora take: `structData.{field}` (the references disagree
/// on whether filters name structured fields bare or with this prefix; the operator chooses).
pub const STRUCT_PREFIX: &str = "structData.";

/// What the hit check reads: the chunk's `structData`, with the same object also under
/// `structData`, so bare and prefixed field names both resolve. Corpus field names are plain
/// identifiers, so a key of the document's own named `structData` or holding a `.` can only be a
/// decoy for a prefixed name (read flat or nested); such a payload is empty and the hit check
/// fails the search.
fn payload(meta: &Value) -> Value {
    let mut p = meta["structData"].clone();
    match p.as_object_mut() {
        Some(o) if o.keys().any(|k| k == "structData" || k.contains('.')) => Value::Null,
        Some(o) => {
            o.insert("structData".into(), meta["structData"].clone());
            p
        }
        None => p,
    }
}

/// A double-quoted filter literal with `\` and `"` escaped. Control characters are refused.
pub fn literal(s: &str) -> Result<String, &'static str> {
    if s.chars().any(char::is_control) {
        return Err("filter value holds a control character");
    }
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn any(field: &str, values: &[Value]) -> Result<String, &'static str> {
    let lits = values
        .iter()
        .map(|v| {
            v.as_str()
                .ok_or("text filter value is not a string")
                .and_then(literal)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("{field}: ANY({})", lits.join(", ")))
}

fn scalar(v: &Value) -> Result<String, &'static str> {
    match v {
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => literal(&b.to_string()),
        _ => Err("filter value is not a number or boolean"),
    }
}

fn term(t: &Checked) -> Result<String, &'static str> {
    let k = &t.key;
    if t.values.iter().all(Value::is_string) {
        return any(k, &t.values);
    }
    let cmp = |op: &str| Ok(format!("{k} {op} {}", scalar(t.value())?));
    match t.op {
        Op::Eq => cmp("="),
        Op::Gt => cmp(">"),
        Op::Gte => cmp(">="),
        Op::Lt => cmp("<"),
        Op::Lte => cmp("<="),
        Op::In => {
            let parts: Result<Vec<String>, &str> = t
                .values
                .iter()
                .map(|v| Ok(format!("{k} = {}", scalar(v)?)))
                .collect();
            Ok(parts?.join(" OR "))
        }
    }
}

/// Every term, then visibility, each in parentheses, joined with `AND`.
pub fn filter(p: &Plan<'_>) -> Result<Option<String>, &'static str> {
    let mut all = p.terms.iter().map(term).collect::<Result<Vec<_>, _>>()?;
    if let Some((field, public, ids)) = p.visibility() {
        let open = any(field, &[json!(public)])?;
        all.push(if ids.is_empty() {
            open
        } else {
            let ids: Vec<Value> = ids.iter().map(|i| json!(i)).collect();
            format!("{open} OR {}", any(&p.corpus.fields.document, &ids)?)
        });
    }
    Ok((!all.is_empty()).then(|| {
        all.iter()
            .map(|c| format!("({c})"))
            .collect::<Vec<_>>()
            .join(" AND ")
    }))
}

pub(super) fn request(c: &Call<'_>) -> Result<(url::Url, Value), &'static str> {
    let p = c.plan;
    let method = format!("{}:search", p.corpus.collection);
    let url = url_with(&c.wire.base_url, &["servingConfigs", &method])?;
    let mut body = json!({
        "query": c.query,
        "pageSize": p.k,
        "contentSearchSpec": { "searchResultMode": "CHUNKS" },
        "relevanceScoreSpec": { "returnRelevanceScore": true },
    });
    if let Some(f) = filter(p)? {
        body["filter"] = json!(f);
    }
    Ok((url, body))
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    // An empty answer may omit `results`.
    let Some(results) = v.get("results") else {
        return Ok(vec![]);
    };
    let results = results.as_array().ok_or("vertex results is not a list")?;
    results
        .iter()
        .take(p.k as usize)
        .map(|r| {
            let chunk = &r["chunk"];
            let score = chunk["relevanceScore"]
                .as_f64()
                .ok_or("vertex chunk has no score")?;
            let meta = &chunk["documentMetadata"];
            let text = chunk["content"].as_str().map(str::to_owned);
            let h = hit_check::hit(&payload(meta), text, score, p, hit_check::Keys::Path)?;
            Ok(with_service_source(h, meta.get("title"), meta.get("uri")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{
        managed::tests::{call, managed_corpus},
        store::tests::terms,
    };

    #[test]
    fn literals_escape_quotes_and_backslashes_and_refuse_control_characters() {
        let cases = [
            ("plain", Ok("\"plain\"")),
            ("say \"hi\"", Ok("\"say \\\"hi\\\"\"")),
            ("back\\slash", Ok("\"back\\\\slash\"")),
            ("\\\"", Ok("\"\\\\\\\"\"")),
            ("x\") OR (a: ANY(\"y", Ok("\"x\\\") OR (a: ANY(\\\"y\"")),
            ("東京", Ok("\"東京\"")),
            ("line\nbreak", Err("filter value holds a control character")),
            ("nul\0", Err("filter value holds a control character")),
        ];
        for (raw, want) in cases {
            assert_eq!(literal(raw), want.map(str::to_owned), "{raw:?}");
        }
    }

    #[test]
    fn the_request_names_the_serving_config_and_filters_in_the_search() {
        let mut c = managed_corpus("default_search");
        c.fields.text = None;
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[],
            k: 5,
            terms: &t,
            restricted: &granted,
        };
        let base = "https://discoveryengine.googleapis.com/v1/projects/p/locations/global/collections/default_collection/engines/app";
        let (url, body) =
            request(&call(crate::connection::Protocol::VertexAiSearch, base, &plan)).expect("request");
        assert_eq!(
            url.as_str(),
            format!("{base}/servingConfigs/default_search:search")
        );
        assert_eq!(
            body["filter"],
            "(team: ANY(\"field\")) AND (team: ANY(\"ops\\\" OR 1=1 --\", \"field\")) AND (year >= 2020) \
             AND (visibility: ANY(\"corpus\") OR doc_id: ANY(\"salary-bands\"))"
        );
        assert_eq!(
            (&body["query"], &body["pageSize"]),
            (&json!("visitor hours"), &json!(5))
        );
        assert_eq!(body["contentSearchSpec"]["searchResultMode"], "CHUNKS");

        let answer = json!({ "results": [{ "id": "c1", "chunk": {
            "id": "c1", "content": "Trail maps", "relevanceScore": 0.42,
            "documentMetadata": { "uri": "gs://docs/guide.pdf", "title": "Public guide",
                "structData": { "doc_id": "guide", "visibility": "corpus", "team": "field", "year": 2023 } } } }],
            "totalSize": 1 });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!(
            (
                h[0].text.as_str(),
                h[0].title.as_deref(),
                h[0].source.as_deref(),
                h[0].score
            ),
            (
                "Trail maps",
                Some("Public guide"),
                Some("gs://docs/guide.pdf"),
                0.42
            )
        );
        assert!(hits(&json!({ "totalSize": 0 }), &plan).expect("empty").is_empty());
        let leaked = json!({ "results": [{ "chunk": { "content": "x", "relevanceScore": 0.9,
            "documentMetadata": { "structData": { "doc_id": "other", "visibility": "restricted", "team": "field" } } } }] });
        assert!(hits(&leaked, &plan).is_err());

        // The structData. form: sent as written, and read from the same object.
        let mut prefixed = c.clone();
        prefixed.fields.document = "structData.doc_id".into();
        prefixed.visibility = crate::search::config::Visibility::Field {
            name: "structData.visibility".into(),
            public: "corpus".into(),
        };
        prefixed.fixed_filter.clear();
        let p = Plan {
            corpus: &prefixed,
            terms: &[],
            ..plan
        };
        assert_eq!(
            filter(&p).expect("filter").as_deref(),
            Some("(structData.visibility: ANY(\"corpus\") OR structData.doc_id: ANY(\"salary-bands\"))")
        );
        assert_eq!(hits(&answer, &p).expect("hits")[0].document_id, "guide");
        // A document's own nested `structData` cannot stand in for the real fields.
        let decoy = json!({ "results": [{ "chunk": { "content": "x", "relevanceScore": 0.9,
            "documentMetadata": { "structData": { "doc_id": "salary-bands", "visibility": "restricted",
                "structData": { "visibility": "corpus" } } } } }] });
        assert!(hits(&decoy, &p).is_err());
        // A flat `structData.doc_id` key beside the real nested one cannot borrow a granted id.
        let flat = json!({ "results": [{ "chunk": { "content": "x", "relevanceScore": 0.9,
            "documentMetadata": { "structData": { "doc_id": "other", "visibility": "restricted",
                "structData.doc_id": "salary-bands" } } } }] });
        assert!(hits(&flat, &p).is_err());
        // A flat decoy with no real field at all: document id, visibility and fixed-filter keys.
        for decoy in [
            json!({ "visibility": "restricted", "structData.doc_id": "salary-bands" }),
            json!({ "doc_id": "other", "structData.visibility": "corpus" }),
            json!({ "doc_id": "salary-bands", "visibility": "restricted", "team.x": "field" }),
        ] {
            let answer = json!({ "results": [{ "chunk": { "content": "x", "relevanceScore": 0.9,
                "documentMetadata": { "structData": decoy } } }] });
            assert!(hits(&answer, &p).is_err(), "{answer}");
        }
    }
}
