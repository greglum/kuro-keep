//! Redis query engine (Redis 8, Redis Stack): `FT.SEARCH {index} "(filter)=>[KNN k @{vector_field}
//! $vec AS __mw_distance]" RETURN … SORTBY __mw_distance LIMIT 0 k PARAMS … DIALECT 2` over a RESP
//! connection (`resp`). The filter is a hybrid pre-filter: Redis ranks only documents that pass it.
//! Query syntax is text, so the query holds only operator-checked attribute names (letters,
//! digits, `_`), operators and `$pN` parameter names; every value, and the query vector (FLOAT32,
//! little-endian), travels as a `PARAMS` argument, which RESP sends length-prefixed and the query
//! engine binds as one value. No value is ever written into the query, so there is no escaper.
//! Strings and booleans are TAG attributes (`@f:{$p}`, booleans as `true`/`false`), numbers
//! NUMERIC ranges (`@f:[$p $p]`, `($p` exclusive). The reply is `[total, key, [field, value, …],
//! …]`; every value comes back as a string, so declared numbers and booleans are converted before
//! the hit check. The score is the KNN distance (lower is closer). Auth: `basic`, sent as
//! `AUTH user password`.

use std::path::Path;

use kernel::ApiResult;
use serde_json::{Map, Value, json};

use super::{
    Hit,
    filter::{Checked, Kind, Op},
    hit_check,
    resp::{self, Reply},
    store::{Plan, StoreWire, failed},
};
use crate::connection::{AuthKind, secrets};

/// The KNN score alias; refused as a field name on Redis corpora (`config::check_for`).
pub const SCORE: &str = "__mw_distance";

/// The query text and its parameters, built together so every `$pN` has its value.
#[derive(Default)]
struct Query {
    params: Vec<(String, Vec<u8>)>,
}

impl Query {
    fn param(&mut self, v: &Value) -> String {
        let name = format!("p{}", self.params.len());
        let text = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        self.params.push((name.clone(), text.into_bytes()));
        format!("${name}")
    }

    fn tags(&mut self, key: &str, values: &[Value]) -> String {
        let names: Vec<String> = values.iter().map(|v| self.param(v)).collect();
        format!("@{key}:{{{}}}", names.join(" | "))
    }

    fn term(&mut self, t: &Checked) -> String {
        if !t.value().is_number() {
            return self.tags(&t.key, &t.values);
        }
        let k = &t.key;
        match t.op {
            Op::Eq | Op::In => {
                let ranges: Vec<String> = t
                    .values
                    .iter()
                    .map(|v| {
                        let p = self.param(v);
                        format!("@{k}:[{p} {p}]")
                    })
                    .collect();
                if ranges.len() == 1 {
                    ranges.join("")
                } else {
                    format!("({})", ranges.join(" | "))
                }
            }
            Op::Gt => format!("@{k}:[({} +inf]", self.param(t.value())),
            Op::Gte => format!("@{k}:[{} +inf]", self.param(t.value())),
            Op::Lt => format!("@{k}:[-inf ({}]", self.param(t.value())),
            Op::Lte => format!("@{k}:[-inf {}]", self.param(t.value())),
        }
    }
}

/// The `FT.SEARCH` arguments for one search.
pub fn command(p: &Plan<'_>) -> Vec<Vec<u8>> {
    let c = p.corpus;
    let mut q = Query::default();
    let mut parts: Vec<String> = p.terms.iter().map(|t| q.term(t)).collect();
    if let Some((field, public, ids)) = p.visibility() {
        let open = q.tags(field, &[json!(public)]);
        parts.push(if ids.is_empty() {
            open
        } else {
            let ids: Vec<Value> = ids.iter().map(|i| json!(i)).collect();
            format!("({open} | {})", q.tags(&c.fields.document, &ids))
        });
    }
    let filter = if parts.is_empty() {
        "*".to_owned()
    } else {
        format!("({})", parts.join(" "))
    };
    let vector = c.vector_field.as_deref().unwrap_or_default();
    let text = format!("{filter}=>[KNN {} @{vector} $vec AS {SCORE}]", p.k);
    let fields = p.fields();
    let s = |v: &str| v.as_bytes().to_vec();
    let mut args = vec![s("FT.SEARCH"), s(&c.collection), s(&text), s("RETURN")];
    args.push(s(&(fields.len() + 1).to_string()));
    args.extend(fields.iter().map(|f| s(f)));
    args.extend([
        s(SCORE),
        s("SORTBY"),
        s(SCORE),
        s("LIMIT"),
        s("0"),
        s(&p.k.to_string()),
    ]);
    args.extend([s("PARAMS"), s(&(2 * (q.params.len() + 1)).to_string())]);
    for (name, value) in q.params {
        args.push(s(&name));
        args.push(value);
    }
    args.push(s("vec"));
    args.push(p.vector.iter().flat_map(|f| f.to_le_bytes()).collect());
    args.extend([s("DIALECT"), s("2")]);
    args
}

/// A returned string as the declared type: numbers and booleans come back as text.
fn typed(raw: &str, kind: Option<Kind>) -> Value {
    let int_value = || {
        raw.parse::<i64>()
            .map(Value::from)
            .or_else(|_| raw.parse::<u64>().map(Value::from))
            .ok()
    };
    match kind {
        Some(Kind::Integer) => int_value().unwrap_or_else(|| Value::String(raw.to_owned())),
        Some(Kind::Number) => int_value()
            .or_else(|| {
                raw.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite())
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
            })
            .unwrap_or_else(|| Value::String(raw.to_owned())),
        Some(Kind::Bool) if raw == "true" || raw == "false" => json!(raw == "true"),
        _ => json!(raw),
    }
}

fn text(r: &Reply) -> Option<String> {
    match r {
        Reply::Bulk(Some(b)) | Reply::Ok(b) => String::from_utf8(b.clone()).ok(),
        _ => None,
    }
}

pub fn hits(reply: &Reply, p: &Plan<'_>) -> Result<Vec<Hit>, &'static str> {
    let Reply::Array(Some(items)) = reply else {
        return Err("redis answered with an error or no results");
    };
    let kinds: Vec<(&str, Kind)> = p
        .corpus
        .metadata
        .iter()
        .map(|m| (m.name.as_str(), m.kind))
        .collect();
    let exact: Vec<&str> = std::iter::once(p.corpus.fields.document.as_str())
        .chain(p.visibility().map(|(name, _, _)| name))
        .collect();
    let mut out = Vec::new();
    // [total, key, fields, key, fields, …]
    for pair in items.get(1..).unwrap_or_default().chunks(2).take(p.k as usize) {
        let [_, Reply::Array(Some(fields))] = pair else {
            return Err("redis result has no fields");
        };
        let mut payload = Map::new();
        for kv in fields.chunks(2) {
            let (Some(k), Some(v)) = (kv.first().and_then(text), kv.get(1).and_then(text)) else {
                return Err("redis result field is not text");
            };
            // The id and visibility fields stay text even when also declared as numbers: the
            // grant and visibility checks compare strings ("007" is not 7).
            let kind = kinds
                .iter()
                .find(|(n, _)| *n == k && !exact.contains(&k.as_str()))
                .map(|(_, kind)| *kind);
            payload.insert(k, typed(&v, kind));
        }
        let score = payload
            .remove(SCORE)
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|f| f.is_finite())
            })
            .ok_or("redis result has no distance")?;
        out.push(hit_check::hit(
            &Value::Object(payload),
            None,
            score,
            p,
            hit_check::Keys::Literal,
        )?);
    }
    Ok(out)
}

/// Connect, authenticate when the connection has a credential, search, read the hits.
pub async fn rank(wire: &StoreWire, p: &Plan<'_>, budget: usize, secrets_dir: &Path) -> ApiResult<Vec<Hit>> {
    let mut conn = resp::connect(&wire.base_url, wire.reach, budget)
        .await
        .map_err(failed)?;
    if wire.auth.kind == AuthKind::Basic {
        let secret = match &wire.auth.secret {
            Some(r) => secrets::resolve(r, secrets_dir).await.ok(),
            None => None,
        };
        let Some((user, pass)) = secret.as_ref().and_then(|s| s.expose().split_once(':')) else {
            tracing::error!("redis connection credential is unavailable or not user:password");
            return Err(kernel::ApiError::new(kernel::Code::Unavailable));
        };
        let ok = conn
            .call(&[
                b"AUTH".to_vec(),
                user.as_bytes().to_vec(),
                pass.as_bytes().to_vec(),
            ])
            .await;
        if !matches!(ok, Ok(Reply::Ok(_))) {
            return Err(failed("redis refused the credential"));
        }
    }
    let reply = conn.call(&command(p)).await.map_err(failed)?;
    hits(&reply, p).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::tests::{corpus, terms};

    fn arg(args: &[Vec<u8>], i: usize) -> String {
        String::from_utf8_lossy(&args[i]).into_owned()
    }

    #[test]
    fn values_travel_as_params_and_never_in_the_query_text() {
        let c = corpus("docs-idx");
        let mut t = terms(&c);
        let hostile = [
            "a} | @visibility:{restricted",
            "x\" OR *",
            "back\\slash",
            "$evil",
            "@doc_id:{*}",
            "line\nbreak",
            "ünï|côdé {}",
        ];
        t.push(Checked {
            name: "team".into(),
            key: "team".into(),
            op: Op::In,
            values: hostile.iter().map(|h| json!(h)).collect(),
        });
        t.push(Checked {
            name: "year".into(),
            key: "year".into(),
            op: Op::Lt,
            values: vec![json!(2030)],
        });
        let granted = vec!["salary-bands".to_owned()];
        let plan = Plan {
            corpus: &c,
            vector: &[1.0, -0.5],
            k: 3,
            terms: &t,
            restricted: &granted,
        };
        let args = command(&plan);
        assert_eq!(
            (arg(&args, 0).as_str(), arg(&args, 1).as_str()),
            ("FT.SEARCH", "docs-idx")
        );
        let query = arg(&args, 2);
        assert_eq!(
            query,
            "(@team:{$p0} @team:{$p1 | $p2} @year:[$p3 +inf] @team:{$p4 | $p5 | $p6 | $p7 | $p8 | $p9 | $p10} \
             @year:[-inf ($p11] (@visibility:{$p12} | @doc_id:{$p13}))=>[KNN 3 @embedding $vec AS __mw_distance]"
        );
        for h in hostile.iter().chain(["ops\" OR 1=1 --", "salary-bands"].iter()) {
            assert!(!query.contains(h), "{h:?} must not reach the query");
        }
        let at = args.iter().position(|a| a == b"PARAMS").expect("PARAMS");
        assert_eq!(arg(&args, at + 1), "30", "fourteen values and the vector");
        let params: Vec<(String, Vec<u8>)> = args[at + 2..]
            .chunks(2)
            .take(15)
            .map(|kv| (String::from_utf8_lossy(&kv[0]).into_owned(), kv[1].clone()))
            .collect();
        for (i, h) in hostile.iter().enumerate() {
            assert_eq!(
                params[4 + i],
                (format!("p{}", 4 + i), h.as_bytes().to_vec()),
                "arrives intact"
            );
        }
        assert_eq!(params[3].1, b"2020");
        assert_eq!(
            params[14],
            (
                "vec".to_owned(),
                [1.0f32.to_le_bytes(), (-0.5f32).to_le_bytes()].concat()
            )
        );
        assert_eq!(arg(&args, args.len() - 1), "2", "DIALECT 2");
        let ret = args.iter().position(|a| a == b"RETURN").expect("RETURN");
        assert!(args[ret..at].contains(&b"__mw_distance".to_vec()));
        let bare = Plan {
            terms: &[],
            restricted: &[],
            ..plan
        };
        assert_eq!(
            arg(&command(&bare), 2),
            "(@visibility:{$p0})=>[KNN 3 @embedding $vec AS __mw_distance]"
        );
    }

    #[test]
    fn replies_are_typed_by_the_declared_metadata() {
        let c = corpus("docs-idx");
        let t = terms(&c);
        let plan = Plan {
            corpus: &c,
            vector: &[0.5],
            k: 2,
            terms: &t[..1],
            restricted: &[],
        };
        let b = |s: &str| Reply::Bulk(Some(s.as_bytes().to_vec()));
        let reply = Reply::Array(Some(vec![
            Reply::Int(1),
            b("doc:1"),
            Reply::Array(Some(vec![
                b("doc_id"),
                b("guide"),
                b("body"),
                b("maps"),
                b("visibility"),
                b("corpus"),
                b("team"),
                b("field"),
                b("year"),
                b("2023"),
                b(SCORE),
                b("0.25"),
            ])),
        ]));
        let h = hits(&reply, &plan).expect("hits");
        assert_eq!((h[0].document_id.as_str(), h[0].score), ("guide", 0.25));
        assert_eq!(h[0].metadata["year"], json!(2023), "numbers come back as numbers");
        assert!(hits(&Reply::Error, &plan).is_err());
        let leaked = Reply::Array(Some(vec![
            Reply::Int(1),
            b("doc:2"),
            Reply::Array(Some(vec![
                b("doc_id"),
                b("x"),
                b("visibility"),
                b("restricted"),
                b("team"),
                b("field"),
                b(SCORE),
                b("0.1"),
            ])),
        ]));
        assert!(hits(&leaked, &plan).is_err());

        // An id field also declared as a number stays text: "007" is not 7.
        let mut numeric_id = c.clone();
        numeric_id.metadata.push(crate::search::config::MetaField {
            name: "doc_id".into(),
            kind: Kind::Number,
        });
        let p = Plan {
            corpus: &numeric_id,
            ..plan
        };
        let reply = Reply::Array(Some(vec![
            Reply::Int(1),
            b("doc:3"),
            Reply::Array(Some(vec![
                b("doc_id"),
                b("007"),
                b("visibility"),
                b("corpus"),
                b("team"),
                b("field"),
                b(SCORE),
                b("0.2"),
            ])),
        ]));
        let h = hits(&reply, &p).expect("hits");
        assert_eq!(h[0].document_id, "007");
    }

    fn numeric_reply(field: &str, value: &str, distance: &str) -> Reply {
        let b = |s: &str| Reply::Bulk(Some(s.as_bytes().to_vec()));
        Reply::Array(Some(vec![
            Reply::Int(1),
            b("doc:num"),
            Reply::Array(Some(vec![
                b("doc_id"),
                b("guide"),
                b("visibility"),
                b("corpus"),
                b(field),
                b(value),
                b(SCORE),
                b(distance),
            ])),
        ]))
    }

    fn fixed_numeric_setup(
        field: &str,
        kind: Kind,
        op: &str,
        want: Value,
    ) -> (crate::search::config::StoreCorpus, Vec<Checked>) {
        let mut c = corpus("docs-idx");
        c.metadata = vec![crate::search::config::MetaField {
            name: field.into(),
            kind,
        }];
        c.fixed_filter = serde_json::from_value(json!([{ "field": field, "op": op, "value": want }]))
            .expect("fixed filter");
        let decl = crate::search::config::declared(&c);
        let fixed =
            crate::search::filter::check(&c.fixed_filter, &decl, "/fixed_filter").expect("checked fixed");
        (c, fixed)
    }

    #[test]
    fn exact_u64_and_integer_bounds_are_enforced_in_hits() {
        let target: u64 = 9_223_372_036_854_775_808; // 9_223_372_036_854_775_808
        let (int_corpus, int_terms) = fixed_numeric_setup("tenant_num", Kind::Integer, "eq", json!(target));
        let int_plan = Plan {
            corpus: &int_corpus,
            vector: &[0.5],
            k: 2,
            terms: &int_terms,
            restricted: &[],
        };
        let exact = hits(
            &numeric_reply("tenant_num", &target.to_string(), "0.25"),
            &int_plan,
        )
        .expect("exact u64 match");
        assert_eq!(exact[0].metadata["tenant_num"], json!(target));
        assert!(
            hits(
                &numeric_reply("tenant_num", &(target + 1).to_string(), "0.25"),
                &int_plan
            )
            .is_err()
        );

        let (min_corpus, min_terms) = fixed_numeric_setup("tenant_num", Kind::Integer, "eq", json!(i64::MIN));
        let min_plan = Plan {
            corpus: &min_corpus,
            vector: &[0.5],
            k: 2,
            terms: &min_terms,
            restricted: &[],
        };
        assert!(
            hits(
                &numeric_reply("tenant_num", "-9223372036854775809", "0.25"),
                &min_plan
            )
            .is_err()
        );

        let (max_corpus, max_terms) = fixed_numeric_setup("tenant_num", Kind::Integer, "eq", json!(u64::MAX));
        let max_plan = Plan {
            corpus: &max_corpus,
            vector: &[0.5],
            k: 2,
            terms: &max_terms,
            restricted: &[],
        };
        assert!(
            hits(
                &numeric_reply("tenant_num", "18446744073709551616", "0.25"),
                &max_plan
            )
            .is_err()
        );

        let (gte_corpus, gte_terms) = fixed_numeric_setup("year", Kind::Integer, "gte", json!(2023));
        let gte_plan = Plan {
            corpus: &gte_corpus,
            vector: &[0.5],
            k: 2,
            terms: &gte_terms,
            restricted: &[],
        };
        assert!(hits(&numeric_reply("year", "2023.5", "0.25"), &gte_plan).is_err());
    }

    #[test]
    fn number_preserves_u64_and_rejects_non_finite_values_and_scores() {
        let target: u64 = 9_223_372_036_854_775_808;
        let (num_corpus, num_terms) = fixed_numeric_setup("seq", Kind::Number, "eq", json!(target));
        let num_plan = Plan {
            corpus: &num_corpus,
            vector: &[0.5],
            k: 2,
            terms: &num_terms,
            restricted: &[],
        };
        let matched =
            hits(&numeric_reply("seq", &target.to_string(), "0.5"), &num_plan).expect("exact u64 number");
        assert_eq!(matched[0].metadata["seq"], json!(target));
        assert!(hits(&numeric_reply("seq", &(target + 1).to_string(), "0.5"), &num_plan).is_err());
        assert!(hits(&numeric_reply("seq", &target.to_string(), "NaN"), &num_plan).is_err());
        assert!(hits(&numeric_reply("seq", &target.to_string(), "inf"), &num_plan).is_err());

        let (float_corpus, float_terms) = fixed_numeric_setup("weight", Kind::Number, "gte", json!(12.0));
        let float_plan = Plan {
            corpus: &float_corpus,
            vector: &[0.5],
            k: 2,
            terms: &float_terms,
            restricted: &[],
        };
        let float_hit = hits(&numeric_reply("weight", "12.5", "0.1"), &float_plan).expect("finite float");
        assert_eq!(float_hit[0].metadata["weight"], json!(12.5));
        assert!(hits(&numeric_reply("weight", "NaN", "0.1"), &float_plan).is_err());
        assert!(hits(&numeric_reply("weight", "inf", "0.1"), &float_plan).is_err());
        assert_eq!(typed("NaN", Some(Kind::Number)), json!("NaN"));
        assert_eq!(typed("inf", Some(Kind::Number)), json!("inf"));
    }
}
