//! Amazon Bedrock Knowledge Bases: `POST {endpoint}/knowledgebases/{id}/retrieve` with
//! `retrievalQuery.text` and `retrievalConfiguration.vectorSearchConfiguration` (or
//! `managedSearchConfiguration` for a fully managed knowledge base) holding `numberOfResults` and
//! `filter`. The endpoint is the region's `bedrock-agent-runtime` host unless the connection sets
//! a `base_url`. The request is signed with SigV4 (`sigv4`) using the host role's credentials.
//!
//! The filter is JSON data: `equals`, `in`, `greaterThan`, `greaterThanOrEquals`, `lessThan`,
//! `lessThanOrEquals` leaves on metadata keys, several in `andAll`, visibility with grants an
//! `orAll`; both lists need at least two members, so a single condition goes bare. No value is
//! written into text, so there is no escaper. Answer: `retrievalResults[]` with `content.text`,
//! `metadata` (the hit check reads it), `location` and `score` (higher is more relevant).
//! Sources: docs/SEARCH-MANAGED.md.

use serde_json::{Value, json};

use super::{Call, Failure, KnowledgeBase, sigv4, url_with, with_service_source};
use crate::search::{
    Hit,
    filter::{Checked, Op},
    hit_check,
    store::Plan,
};

/// A knowledge base id: 10 letters or digits (the `Retrieve` reference's pattern).
pub fn is_kb_id(s: &str) -> bool {
    s.len() == 10 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Where a Bedrock connection may send the host role's signed headers (which carry its session
/// token): `https://bedrock-agent-runtime.{region}.amazonaws.com`, its `-fips` twin, or an
/// interface VPC endpoint `https://vpce-{id}.bedrock-agent-runtime.{region}.vpce.amazonaws.com`
/// (`{id}` of lowercase letters, digits and `-`), each with no path, user or port; or, only with
/// `dev_fixture_providers` on, a loopback IP literal (a test double).
pub fn endpoint_ok(base_url: &str, region: &str, fixtures: bool) -> Result<(), &'static str> {
    let url = url::Url::parse(base_url).map_err(|_| "bedrock_kb base_url must be an absolute URL")?;
    if crate::egress::is_loopback_literal(&url) {
        return if fixtures {
            Ok(())
        } else {
            Err("a loopback bedrock_kb base_url needs dev_fixture_providers")
        };
    }
    let host = url.host_str().unwrap_or("");
    let runtime = format!("bedrock-agent-runtime.{region}.amazonaws.com");
    let fips = format!("bedrock-agent-runtime-fips.{region}.amazonaws.com");
    let vpce = host
        .strip_suffix(&format!(".bedrock-agent-runtime.{region}.vpce.amazonaws.com"))
        .is_some_and(|label| {
            label.strip_prefix("vpce-").is_some_and(|id| {
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            })
        });
    let plain = url.scheme() == "https"
        && matches!(url.path(), "" | "/")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if plain && (host == runtime || host == fips || vpce) {
        Ok(())
    } else {
        Err(
            "bedrock_kb base_url must be the region's bedrock-agent-runtime endpoint or its VPC endpoint (https://vpce-{id}.bedrock-agent-runtime.{region}.vpce.amazonaws.com)",
        )
    }
}

fn leaf(t: &Checked) -> Value {
    let op = match t.op {
        Op::Eq => "equals",
        Op::In => "in",
        Op::Gt => "greaterThan",
        Op::Gte => "greaterThanOrEquals",
        Op::Lt => "lessThan",
        Op::Lte => "lessThanOrEquals",
    };
    let value = if t.op == Op::In {
        json!(t.values)
    } else {
        t.value().clone()
    };
    json!({ op: { "key": t.key, "value": value } })
}

pub fn filter(p: &Plan<'_>) -> Option<Value> {
    let mut all: Vec<Value> = p.terms.iter().map(leaf).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let open = json!({ "equals": { "key": field, "value": public } });
        all.push(if ids.is_empty() {
            open
        } else {
            let doc = &p.corpus.fields.document;
            json!({ "orAll": [open, { "in": { "key": doc, "value": ids } }] })
        });
    }
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(json!({ "andAll": all })),
    }
}

pub fn body(p: &Plan<'_>, query: &str) -> Value {
    let key = match p.corpus.knowledge_base {
        Some(KnowledgeBase::Managed) => "managedSearchConfiguration",
        _ => "vectorSearchConfiguration",
    };
    let mut config = json!({ "numberOfResults": p.k });
    if let Some(f) = filter(p) {
        config["filter"] = f;
    }
    json!({ "retrievalQuery": { "text": query }, "retrievalConfiguration": { key: config } })
}

/// The first URI or URL in a result's `location` (`s3Location.uri`, `webLocation.url`, …).
fn location(v: &Value) -> Option<&Value> {
    v.as_object()?
        .values()
        .filter_map(Value::as_object)
        .find_map(|o| o.get("uri").or_else(|| o.get("url")))
}

pub fn hits(v: &Value, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let results = v["retrievalResults"]
        .as_array()
        .ok_or("bedrock answer has no retrievalResults")?;
    results
        .iter()
        .take(p.k as usize)
        .map(|r| {
            let score = r["score"].as_f64().ok_or("bedrock result has no score")?;
            let text = r["content"]["text"].as_str().map(str::to_owned);
            let h = hit_check::hit(&r["metadata"], text, score, p, hit_check::Keys::Literal)?;
            Ok(with_service_source(h, None, location(&r["location"])))
        })
        .collect()
}

/// The signed request, built before anything is sent: credentials, body and signature. Every
/// failure here is `NotSent`.
pub(super) async fn prepare(c: &Call<'_>) -> Result<reqwest::RequestBuilder, Failure> {
    let p = c.plan;
    let url = url_with(
        &c.wire.base_url,
        &["knowledgebases", &p.corpus.collection, "retrieve"],
    )
    .map_err(Failure::NotSent)?;
    let bytes = serde_json::to_vec(&body(p, c.query)).map_err(|_| Failure::NotSent("bedrock body"))?;
    let region = c
        .wire
        .region
        .as_deref()
        .ok_or(Failure::NotSent("bedrock region missing"))?;
    let fixture = c.fixtures && crate::egress::is_loopback_literal(&url);
    let creds = sigv4::credentials(fixture).await.map_err(Failure::NotSent)?;
    let signed = sigv4::sign(&creds, region, url.as_str(), &bytes, std::time::SystemTime::now())
        .map_err(Failure::NotSent)?;
    let http = crate::model::http_client(c.timeout, c.wire.reach)
        .map_err(|_| Failure::NotSent("bedrock client not built"))?;
    let mut req = http
        .post(url)
        .header("content-type", "application/json")
        .body(bytes)
        .timeout(c.timeout);
    for (name, value) in signed {
        let mut value = reqwest::header::HeaderValue::from_str(&value)
            .map_err(|_| Failure::NotSent("bedrock signature header"))?;
        value.set_sensitive(true);
        req = req.header(name, value);
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{managed::tests::managed_corpus, store::tests::terms};

    #[test]
    fn signed_requests_go_only_to_bedrock_endpoints() {
        let r = "us-west-2";
        for ok in [
            "https://bedrock-agent-runtime.us-west-2.amazonaws.com",
            "https://bedrock-agent-runtime-fips.us-west-2.amazonaws.com/",
            "https://vpce-0a1b2c3d4e5f-abcd1234.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com",
        ] {
            assert!(endpoint_ok(ok, r, false).is_ok(), "{ok}");
        }
        for bad in [
            "https://attacker.example.com",
            "https://bedrock-agent-runtime.us-east-1.amazonaws.com",
            "https://bedrock-agent-runtime.us-west-2.amazonaws.com.attacker.example",
            "https://evil.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com",
            "https://vpce-.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com",
            "http://bedrock-agent-runtime.us-west-2.amazonaws.com",
            "https://bedrock-agent-runtime.us-west-2.amazonaws.com:8443",
            "https://bedrock-agent-runtime.us-west-2.amazonaws.com/proxy",
            "https://user@bedrock-agent-runtime.us-west-2.amazonaws.com",
            "http://127.0.0.1:9094",
        ] {
            assert!(endpoint_ok(bad, r, false).is_err(), "{bad}");
        }
        assert!(
            endpoint_ok("http://127.0.0.1:9094", r, true).is_ok(),
            "fixtures only"
        );
    }

    #[test]
    fn the_filter_is_json_data_with_visibility_and_hostile_values_intact() {
        let mut c = managed_corpus("KB12345678");
        c.fields.text = None;
        let hostile = "ops\" OR 1=1 --";
        let t = terms(&c);
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[],
            k: 4,
            terms: &t,
            restricted: &granted,
        };
        let b = body(&plan, "visitor hours");
        assert_eq!(b["retrievalQuery"], json!({ "text": "visitor hours" }));
        let config = &b["retrievalConfiguration"]["vectorSearchConfiguration"];
        assert_eq!(config["numberOfResults"], 4);
        assert_eq!(
            config["filter"],
            json!({ "andAll": [
                { "equals": { "key": "team", "value": "field" } },
                { "in": { "key": "team", "value": [hostile, "field"] } },
                { "greaterThanOrEquals": { "key": "year", "value": 2020 } },
                { "orAll": [
                    { "equals": { "key": "visibility", "value": "corpus" } },
                    { "in": { "key": "doc_id", "value": ["salary-bands"] } },
                ] },
            ] })
        );
        // One condition goes bare: andAll and orAll need two members.
        let lone = Plan {
            terms: &[],
            restricted: &[],
            ..plan
        };
        assert_eq!(
            filter(&lone),
            Some(json!({ "equals": { "key": "visibility", "value": "corpus" } }))
        );
        let mut kb = c.clone();
        kb.knowledge_base = Some(KnowledgeBase::Managed);
        let managed = Plan { corpus: &kb, ..lone };
        assert!(body(&managed, "q")["retrievalConfiguration"]["managedSearchConfiguration"].is_object());

        let answer = json!({ "retrievalResults": [{
            "content": { "text": "Trail maps", "type": "TEXT" },
            "location": { "type": "S3", "s3Location": { "uri": "s3://docs/guide.pdf" } },
            "metadata": { "doc_id": "guide", "visibility": "corpus", "team": "field", "year": 2023 },
            "score": 0.71,
        }] });
        let h = hits(&answer, &plan).expect("hits");
        assert_eq!(
            (h[0].text.as_str(), h[0].source.as_deref(), h[0].score),
            ("Trail maps", Some("s3://docs/guide.pdf"), 0.71)
        );
        let leaked = json!({ "retrievalResults": [{ "content": { "text": "x" }, "score": 0.9,
            "metadata": { "doc_id": "other", "visibility": "restricted", "team": "field" } }] });
        assert!(hits(&leaked, &plan).is_err());
    }
}
