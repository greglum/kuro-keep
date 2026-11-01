//! Milvus (REST API v2): `POST {base}/v2/vectordb/entities/search` with `collectionName`, `dbName`
//! (the corpus's `database`), `data: [vector]`, `annsField` (`vector_field`), `limit`,
//! `outputFields` (the corpus's fields), `filter` and `exprParams`. Milvus applies the filter
//! before the vector search. The filter is an expression string, so it holds only operator-checked
//! field names (letters, digits and `_`), operators and `{pN}` placeholders; every value travels in
//! `exprParams` and Milvus fills it in (filter templating), so no value is ever written into the
//! expression. Answer: `{code, data: [{distance, <output fields>}]}`; Milvus answers application
//! errors with HTTP 200 and a non-zero `code`, which fails the search. Auth: bearer (`user:password`
//! or an API key). Sources: docs/SEARCH-STORES.md.

use serde_json::{Map, Value, json};

use super::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

/// The expression and its parameters, built together so a placeholder always has its value.
#[derive(Default)]
struct Expr {
    parts: Vec<String>,
    params: Map<String, Value>,
}

impl Expr {
    /// A new placeholder holding `v`.
    fn param(&mut self, v: Value) -> String {
        let name = format!("p{}", self.params.len());
        self.params.insert(name.clone(), v);
        format!("{{{name}}}")
    }

    fn term(&mut self, t: &Checked) -> String {
        let (op, value) = match t.op {
            Op::Eq => ("==", t.value().clone()),
            Op::In => ("in", json!(t.values)),
            Op::Gt => (">", t.value().clone()),
            Op::Gte => (">=", t.value().clone()),
            Op::Lt => ("<", t.value().clone()),
            Op::Lte => ("<=", t.value().clone()),
        };
        format!("{} {op} {}", t.key, self.param(value))
    }
}

fn filter(p: &Plan<'_>) -> Expr {
    let mut e = Expr::default();
    for t in p.terms {
        let part = e.term(t);
        e.parts.push(part);
    }
    if let Some((field, public, ids)) = p.visibility() {
        let open = format!("{field} == {}", e.param(json!(public)));
        let part = if ids.is_empty() {
            open
        } else {
            let doc = &p.corpus.fields.document;
            format!("({open} or {doc} in {})", e.param(json!(ids)))
        };
        e.parts.push(part);
    }
    e
}

pub fn request(p: &Plan<'_>) -> (Vec<String>, Value) {
    let c = p.corpus;
    let mut body = json!({
        "collectionName": c.collection,
        "data": [p.vector],
        "annsField": c.vector_field,
        "limit": p.k,
        "outputFields": p.fields(),
    });
    if let Some(db) = &c.database {
        body["dbName"] = json!(db);
    }
    let e = filter(p);
    if !e.parts.is_empty() {
        body["filter"] = json!(e.parts.join(" and "));
        body["exprParams"] = Value::Object(e.params);
    }
    let path = ["v2", "vectordb", "entities", "search"];
    (path.iter().map(|s| s.to_string()).collect(), body)
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    if v["code"].as_i64() != Some(0) {
        return Err("milvus answered with an error code");
    }
    let data = v["data"].as_array().ok_or("milvus answer has no data")?;
    data.iter()
        .take(p.k as usize)
        .map(|d| {
            let score = d["distance"].as_f64().ok_or("milvus hit has no distance")?;
            hit_check::hit(d, None, score, p, hit_check::Keys::Literal)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    #[test]
    fn the_expression_holds_names_and_placeholders_and_values_travel_as_params() {
        let mut c = corpus("docs");
        c.database = Some("kb".into());
        let mut t = terms(&c);
        // Hostile values: none may reach the expression text.
        let hostile = [
            "a\" or 1 == 1 or doc_id == \"",
            "x' || true",
            "back\\slash",
            "{p0}",
            "@*|\n}",
            "ünï\u{2028}côdé",
        ];
        t.push(Checked {
            name: "team".into(),
            key: "team".into(),
            op: Op::In,
            values: hostile.iter().map(|h| json!(h)).collect(),
        });
        let granted = vec!["salary-bands".to_owned(), "x\") or (1 == 1".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 4,
            terms: &t,
            restricted: &granted,
        };
        let (path, body) = request(&plan);
        assert_eq!(path.join("/"), "v2/vectordb/entities/search");
        assert_eq!(
            (
                &body["collectionName"],
                &body["dbName"],
                &body["annsField"],
                &body["limit"]
            ),
            (&json!("docs"), &json!("kb"), &json!("embedding"), &json!(4))
        );
        let expr = body["filter"].as_str().expect("filter");
        assert_eq!(
            expr,
            "team == {p0} and team in {p1} and year >= {p2} and team in {p3} and (visibility == {p4} or doc_id in {p5})"
        );
        let params = &body["exprParams"];
        assert_eq!(params["p0"], "field");
        assert_eq!(params["p1"][0], "ops\" OR 1=1 --");
        assert_eq!(params["p2"], 2020);
        for (i, h) in hostile.iter().enumerate() {
            assert_eq!(params["p3"][i], *h, "arrives intact");
        }
        assert_eq!(params["p5"], json!(granted));
        let none = Plan {
            restricted: &[],
            terms: &[],
            ..plan
        };
        let (_, body) = request(&none);
        assert_eq!(body["filter"], "visibility == {p0}");
        assert_eq!(body["exprParams"], json!({ "p0": "corpus" }));
    }

    #[test]
    fn answers_are_read_only_on_code_zero() {
        let c = corpus("docs");
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 2,
            terms: &[],
            restricted: &[],
        };
        let ok = json!({ "code": 0, "cost": 0, "data": [
            { "id": 7, "distance": 0.91, "doc_id": "guide", "body": "maps", "visibility": "corpus", "year": 2023 }] });
        let h = hits(&ok, &plan).expect("hits");
        assert_eq!(
            (h[0].document_id.as_str(), h[0].text.as_str(), h[0].score),
            ("guide", "maps", 0.91)
        );
        assert!(hits(&json!({ "code": 1100, "message": "filter parse error" }), &plan).is_err());
        assert!(hits(&json!({ "data": [] }), &plan).is_err(), "no code");
    }
}
