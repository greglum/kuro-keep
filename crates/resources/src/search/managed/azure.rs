//! Azure AI Search: `POST {endpoint}/indexes('{index}')/docs/search.post.search?api-version=…` with
//! `search` (the query text), `queryType: simple`, `top`, `select` (the mapped fields) and
//! `filter`, an OData `$filter` expression. With a mapped `vector_field` the query is hybrid: a
//! `vectorQueries` entry of kind `text` (the index's vectorizer embeds it) with
//! `vectorFilterMode: preFilter`. Answer: `value[]`, each the selected fields plus `@search.score`
//! (higher is more relevant). Auth: `api-key` or a bearer token. Sources: docs/SEARCH-MANAGED.md.
//!
//! The filter is query text, so values go through [`string`] (single quotes doubled, the only
//! escape OData string literals have) and [`search_in`]; numbers and booleans are written from
//! their JSON form; field names are operator-checked (letters, digits, `_`).

use serde_json::{Value, json};

use super::{Call, url_with};
use crate::search::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

/// The API version a new connection stores (the latest stable on 2026-10-30).
pub const API_VERSION: &str = "2026-04-01";

/// An OData string literal: `'…'` with each `'` doubled.
pub fn string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Delimiters `search.in` may split on, tried in order; the first that no value contains is used.
const DELIMITERS: [char; 6] = ['|', ',', ';', '~', '^', '`'];

/// `search.in(field, 'a|b', '|')`: string equality with any listed value. The value list has no
/// escape for its delimiter, so the delimiter is one no value contains; values holding all of
/// them are refused before anything is sent.
pub fn search_in(field: &str, values: &[&str]) -> Result<String, &'static str> {
    let d = DELIMITERS
        .iter()
        .find(|d| values.iter().all(|v| !v.contains(**d)))
        .ok_or("filter values hold every search.in delimiter")?;
    let list = values.join(&d.to_string());
    Ok(format!(
        "search.in({field}, {}, {})",
        string(&list),
        string(&d.to_string())
    ))
}

fn literal(v: &Value) -> Result<String, &'static str> {
    match v {
        Value::String(s) => Ok(string(s)),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err("filter value is not a string, number or boolean"),
    }
}

fn term(t: &Checked) -> Result<String, &'static str> {
    let k = &t.key;
    let cmp = |op: &str| Ok(format!("{k} {op} {}", literal(t.value())?));
    match t.op {
        Op::Eq => cmp("eq"),
        Op::Gt => cmp("gt"),
        Op::Gte => cmp("ge"),
        Op::Lt => cmp("lt"),
        Op::Lte => cmp("le"),
        Op::In => match t.values.iter().map(Value::as_str).collect::<Option<Vec<_>>>() {
            Some(strings) => search_in(k, &strings),
            // Numbers: `search.in` takes strings only, so an `or` of equalities.
            None => {
                let parts: Result<Vec<String>, &str> = t
                    .values
                    .iter()
                    .map(|v| Ok(format!("{k} eq {}", literal(v)?)))
                    .collect();
                Ok(format!("({})", parts?.join(" or ")))
            }
        },
    }
}

/// The OData filter: every term, then visibility, each in parentheses, joined with `and`.
pub fn filter(p: &Plan<'_>) -> Result<Option<String>, &'static str> {
    let mut all = p.terms.iter().map(term).collect::<Result<Vec<_>, _>>()?;
    if let Some((field, public, ids)) = p.visibility() {
        let open = format!("{field} eq {}", string(public));
        all.push(if ids.is_empty() {
            open
        } else {
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            format!("{open} or {}", search_in(&p.corpus.fields.document, &ids)?)
        });
    }
    Ok((!all.is_empty()).then(|| {
        all.iter()
            .map(|c| format!("({c})"))
            .collect::<Vec<_>>()
            .join(" and ")
    }))
}

pub(super) fn request(c: &Call<'_>) -> Result<(url::Url, Value), &'static str> {
    let p = c.plan;
    let index = format!("indexes('{}')", p.corpus.collection);
    let mut url = url_with(&c.wire.base_url, &[&index, "docs", "search.post.search"])?;
    let version = c.wire.api_version.as_deref().unwrap_or(API_VERSION);
    url.query_pairs_mut().append_pair("api-version", version);
    let mut body = json!({
        "search": c.query,
        "queryType": "simple",
        "top": p.k,
        "select": p.fields().join(","),
    });
    if let Some(f) = filter(p)? {
        body["filter"] = json!(f);
    }
    if let Some(field) = &p.corpus.vector_field {
        body["vectorQueries"] = json!([{ "kind": "text", "text": c.query, "fields": field, "k": p.k }]);
        body["vectorFilterMode"] = json!("preFilter");
    }
    Ok((url, body))
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let docs = v["value"].as_array().ok_or("azure answer has no value")?;
    docs.iter()
        .take(p.k as usize)
        .map(|d| {
            let score = d["@search.score"].as_f64().ok_or("azure result has no score")?;
            hit_check::hit(d, None, score, p, hit_check::Keys::Literal)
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
    fn odata_literals_are_escaped_and_search_in_picks_a_free_delimiter() {
        let cases = [
            ("plain", "'plain'"),
            ("O'Brien", "'O''Brien'"),
            ("''", "''''''"),
            ("x' or 1 eq 1 or 'a", "'x'' or 1 eq 1 or ''a'"),
            ("back\\slash", "'back\\slash'"),
            ("東京", "'東京'"),
        ];
        for (raw, want) in cases {
            assert_eq!(string(raw), want, "{raw}");
        }
        assert_eq!(
            search_in("doc", &["a b", "c'd"]).expect("in"),
            "search.in(doc, 'a b|c''d', '|')"
        );
        assert_eq!(
            search_in("doc", &["a|b", "c"]).expect("in"),
            "search.in(doc, 'a|b,c', ',')",
            "a value holding '|' moves the delimiter"
        );
        assert!(search_in("doc", &["|,;~^`"]).is_err(), "no delimiter fits");
    }

    #[test]
    fn the_request_carries_visibility_terms_and_the_query_text() {
        let c = managed_corpus("docs");
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned(), "o'neil".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[],
            k: 3,
            terms: &t,
            restricted: &granted,
        };
        let (url, body) = request(&call(
            crate::connection::Protocol::AzureAiSearch,
            "https://svc.search.windows.net",
            &plan,
        ))
        .expect("request");
        assert_eq!(
            url.as_str(),
            "https://svc.search.windows.net/indexes('docs')/docs/search.post.search?api-version=2026-04-01"
        );
        assert_eq!(
            body["filter"],
            "(team eq 'field') and (search.in(team, 'ops\" OR 1=1 --|field', '|')) and (year ge 2020) \
             and (visibility eq 'corpus' or search.in(doc_id, 'salary-bands|o''neil', '|'))"
        );
        assert_eq!(
            (&body["search"], &body["top"], &body["queryType"]),
            (&json!("visitor hours"), &json!(3), &json!("simple"))
        );
        assert_eq!(body["select"], "doc_id,body,title,url,visibility,year,team");
        assert!(body.get("vectorQueries").is_none());

        let answer = json!({ "value": [
            { "@search.score": 2.5, "doc_id": "guide", "body": "maps", "visibility": "corpus", "team": "field", "year": 2024 },
        ] });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!(
            (h[0].document_id.as_str(), h[0].text.as_str(), h[0].score),
            ("guide", "maps", 2.5)
        );
        let leaked = json!({ "value": [{ "@search.score": 3.0, "doc_id": "other", "visibility": "restricted", "team": "field" }] });
        assert!(hits(&leaked, &plan).is_err());
    }
}
