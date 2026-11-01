//! Weaviate (REST search, preview from 1.39): `POST {base}/v1/search/{collection}/near-vector`
//! with `vector`, `limit`, `where`, `returnProperties` (the corpus's fields), `returnMetadata:
//! ["distance"]`, and `targetVector` (named vector) and `tenant` when mapped. Weaviate pre-filters:
//! the `where` filter builds an allow-list before the vector search. Leaves are `{path: [name],
//! operator, value<Type>}`, the value field chosen by the declared type (`integer` is `valueInt`,
//! `number` `valueNumber`: Weaviate refuses a mismatch); several are wrapped in `And`, an `in` term and visibility with grants
//! are `Or`. Answer: `results[]` with `properties` and `metadata.distance` (lower is closer); the
//! envelope `id` is Weaviate's UUID, so the document id comes from a property. Auth: bearer.
//! GraphQL is not used (deprecated, and its filters are query text). Sources: docs/SEARCH-STORES.md.

use serde_json::{Value, json};

use super::{
    Hit,
    filter::{Checked, Kind, Op},
    hit_check,
    store::Plan,
};

/// A leaf. Weaviate refuses a value field that does not match the property's type, so the
/// declared type picks it: `integer` is an `int` property, `number` a `number` property.
fn leaf(key: &str, operator: &str, v: &Value, kind: Kind) -> Value {
    let typed = match kind {
        Kind::Bool => "valueBoolean",
        Kind::Integer => "valueInt",
        Kind::Number => "valueNumber",
        Kind::String => "valueText",
    };
    json!({ "path": [key], "operator": operator, typed: v })
}

/// The declared type of a store key: `document_id` and visibility are text.
fn kind_of(p: &Plan<'_>, key: &str) -> Kind {
    p.corpus
        .metadata
        .iter()
        .find(|m| m.name == key)
        .map_or(Kind::String, |m| m.kind)
}

fn any(operands: Vec<Value>) -> Value {
    if operands.len() == 1 {
        operands.into_iter().next().unwrap_or(Value::Null)
    } else {
        json!({ "operator": "Or", "operands": operands })
    }
}

fn condition(t: &Checked, kind: Kind) -> Value {
    let operator = match t.op {
        Op::Eq | Op::In => "Equal",
        Op::Gt => "GreaterThan",
        Op::Gte => "GreaterThanEqual",
        Op::Lt => "LessThan",
        Op::Lte => "LessThanEqual",
    };
    any(t.values.iter().map(|v| leaf(&t.key, operator, v, kind)).collect())
}

fn filter(p: &Plan<'_>) -> Option<Value> {
    let mut all: Vec<Value> = p.terms.iter().map(|t| condition(t, kind_of(p, &t.key))).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let doc = &p.corpus.fields.document;
        let mut either = vec![leaf(field, "Equal", &json!(public), Kind::String)];
        either.extend(ids.iter().map(|id| leaf(doc, "Equal", &json!(id), Kind::String)));
        all.push(any(either));
    }
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(json!({ "operator": "And", "operands": all })),
    }
}

pub fn request(p: &Plan<'_>) -> (Vec<String>, Value) {
    let c = p.corpus;
    let mut body = json!({
        "vector": p.vector,
        "limit": p.k,
        "returnProperties": p.fields(),
        "returnMetadata": ["distance"],
    });
    if let Some(f) = filter(p) {
        body["where"] = f;
    }
    if let Some(v) = &c.vector_field {
        body["targetVector"] = json!(v);
    }
    if let Some(t) = &c.tenant {
        body["tenant"] = json!(t);
    }
    let path = ["v1", "search", &c.collection, "near-vector"];
    (path.iter().map(|s| s.to_string()).collect(), body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let results = v["results"].as_array().ok_or("weaviate answer has no results")?;
    results
        .iter()
        .take(p.k as usize)
        .map(|r| {
            let score = r["metadata"]["distance"]
                .as_f64()
                .ok_or("weaviate result has no distance")?;
            hit_check::hit(&r["properties"], None, score, p, hit_check::Keys::Literal)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn where_is_json_with_typed_values_and_visibility_cannot_be_optional() {
        let mut c = corpus("Handbook");
        c.tenant = Some("acme".into());
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned(), "a\"}) { Get".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 4,
            terms: &t,
            restricted: &granted,
        };
        let (path, body) = request(&plan);
        assert_eq!(path.join("/"), "v1/search/Handbook/near-vector");
        assert_eq!(
            (&body["limit"], &body["targetVector"], &body["tenant"]),
            (&json!(4), &json!("embedding"), &json!("acme"))
        );
        let and = &body["where"]["operands"];
        assert_eq!(body["where"]["operator"], "And");
        assert_eq!(
            and[0],
            json!({ "path": ["team"], "operator": "Equal", "valueText": "field" })
        );
        assert_eq!(
            and[1],
            json!({ "operator": "Or", "operands": [
                { "path": ["team"], "operator": "Equal", "valueText": "ops\" OR 1=1 --" },
                { "path": ["team"], "operator": "Equal", "valueText": "field" },
            ] }),
            "in is an Or of Equal, values as JSON"
        );
        assert_eq!(
            and[2],
            json!({ "path": ["year"], "operator": "GreaterThanEqual", "valueNumber": 2020 })
        );
        assert_eq!(and[3]["operator"], "Or");
        assert_eq!(
            and[3]["operands"][2],
            json!({ "path": ["doc_id"], "operator": "Equal", "valueText": "a\"}) { Get" })
        );
        assert_eq!(leaf("x", "Equal", &json!(3), Kind::Integer)["valueInt"], 3);
        assert_eq!(leaf("x", "Equal", &json!(true), Kind::Bool)["valueBoolean"], true);
        let answer = json!({ "results": [{ "id": "6b1c0e1e-0000-4000-8000-000000000001",
            "properties": { "doc_id": "guide", "body": "maps", "visibility": "corpus", "team": "field" },
            "metadata": { "distance": 0.12 } }], "tookMs": 3 });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!((h[0].document_id.as_str(), h[0].score), ("guide", 0.12));
    }
}
