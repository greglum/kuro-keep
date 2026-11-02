//! The search filter language: a list of terms, ANDed, each `{field, op, value}`. Fields are the
//! ones the corpus declares (`document_id` plus its metadata), with a declared type; ops are
//! `eq` and `in` on strings, numbers, integers and booleans (`in` not on booleans) and `gt`,
//! `gte`, `lt`, `lte` on numbers and integers. Anything else is `422 unsupported_option` at the term's pointer, a value of
//! the wrong type `422 validation_failed`. Adapters translate checked terms into their own filter
//! syntax with the values as JSON data or bound parameters, never spliced into query text, and
//! with the operator's store key, never the caller's string.

use kernel::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One term as sent (and as an operator's fixed filter is stored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Term {
    pub field: String,
    pub op: String,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    String,
    Number,
    /// A whole number. Stores that type numbers (Weaviate's `int` and `number` properties) need
    /// to know which one a field is; elsewhere it filters like `number`.
    Integer,
    Bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    In,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Op {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "eq" => Self::Eq,
            "in" => Self::In,
            "gt" => Self::Gt,
            "gte" => Self::Gte,
            "lt" => Self::Lt,
            "lte" => Self::Lte,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::In => "in",
            Self::Gt => "gt",
            Self::Gte => "gte",
            Self::Lt => "lt",
            Self::Lte => "lte",
        }
    }
}

impl Kind {
    /// The ops a field of this type takes.
    pub fn ops(self) -> &'static [Op] {
        match self {
            Self::String => &[Op::Eq, Op::In],
            Self::Number | Self::Integer => &[Op::Eq, Op::In, Op::Gt, Op::Gte, Op::Lt, Op::Lte],
            Self::Bool => &[Op::Eq],
        }
    }

    fn holds(self, v: &Value) -> bool {
        match (self, v) {
            (Self::String, Value::String(s)) => (1..=MAX_STRING).contains(&s.chars().count()),
            (Self::Number, Value::Number(_)) | (Self::Bool, Value::Bool(_)) => true,
            (Self::Integer, Value::Number(n)) => n.is_i64() || n.is_u64(),
            _ => false,
        }
    }
}

/// A field a corpus lets apps filter on: its public name, type and store key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    pub kind: Kind,
    pub key: String,
}

/// A checked term: the store key, the op and its values (one, or the `in` list).
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub name: String,
    pub key: String,
    pub op: Op,
    pub values: Vec<Value>,
}

impl Checked {
    /// The single value of a non-`in` term.
    pub fn value(&self) -> &Value {
        &self.values[0]
    }
}

pub const MAX_TERMS: usize = 16;
pub const MAX_IN: usize = 64;
pub const MAX_STRING: usize = 256;

/// Check `terms` against the declared fields. `at` is the pointer of the list (`/filter`).
pub fn check(terms: &[Term], declared: &[Declared], at: &str) -> ApiResult<Vec<Checked>> {
    if terms.len() > MAX_TERMS {
        return Err(ApiError::validation(format!("at most {MAX_TERMS} filter terms"))
            .field(at)
            .fix(format!("Send at most {MAX_TERMS} terms.")));
    }
    let mut out = Vec::with_capacity(terms.len());
    for (i, t) in terms.iter().enumerate() {
        let here = format!("{at}/{i}");
        let Some(d) = declared.iter().find(|d| d.name == t.field) else {
            let names: Vec<&str> = declared.iter().map(|d| d.name.as_str()).collect();
            return Err(ApiError::unsupported_option(
                format!("{here}/field"),
                format!(
                    "This corpus filters on {}; GET /_mw/api/v1/app lists each corpus's filters.",
                    names.join(", ")
                ),
            ));
        };
        let op = Op::parse(&t.op).filter(|op| d.kind.ops().contains(op));
        let Some(op) = op else {
            let ops: Vec<&str> = d.kind.ops().iter().map(|o| o.as_str()).collect();
            return Err(ApiError::unsupported_option(
                format!("{here}/op"),
                format!("Field {} takes {}.", d.name, ops.join(", ")),
            ));
        };
        let values = match (op, &t.value) {
            (Op::In, Value::Array(vs)) if (1..=MAX_IN).contains(&vs.len()) => vs.clone(),
            (Op::In, _) => vec![],
            (_, v) => vec![v.clone()],
        };
        if values.is_empty() || !values.iter().all(|v| d.kind.holds(v)) {
            let kind = match d.kind {
                Kind::String => "string of 1-256 characters",
                Kind::Number => "number",
                Kind::Integer => "whole number",
                Kind::Bool => "boolean",
            };
            let shape = if op == Op::In {
                format!("a list of 1-{MAX_IN} values, each a {kind}")
            } else {
                format!("a {kind}")
            };
            return Err(ApiError::validation("filter value has the wrong type")
                .field(format!("{here}/value"))
                .fix(format!("Field {} with {} takes {shape}.", d.name, op.as_str())));
        }
        out.push(Checked {
            name: d.name.clone(),
            key: d.key.clone(),
            op,
            values,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn declared() -> Vec<Declared> {
        vec![
            Declared {
                name: "document_id".into(),
                kind: Kind::String,
                key: "doc_id".into(),
            },
            Declared {
                name: "year".into(),
                kind: Kind::Number,
                key: "year".into(),
            },
            Declared {
                name: "draft".into(),
                kind: Kind::Bool,
                key: "draft".into(),
            },
            Declared {
                name: "pages".into(),
                kind: Kind::Integer,
                key: "pages".into(),
            },
        ]
    }

    fn terms(v: serde_json::Value) -> Vec<Term> {
        serde_json::from_value(v).expect("terms")
    }

    #[test]
    fn terms_are_typed_and_refusals_name_the_term() {
        let ok = check(
            &terms(json!([
                { "field": "document_id", "op": "in", "value": ["a", "b"] },
                { "field": "year", "op": "gte", "value": 2020 },
                { "field": "draft", "op": "eq", "value": false },
            ])),
            &declared(),
            "/filter",
        )
        .expect("valid");
        assert_eq!(
            (ok[0].key.as_str(), ok[0].op, ok[0].values.len()),
            ("doc_id", Op::In, 2)
        );
        let refused = |v: serde_json::Value| {
            let e = check(&terms(v), &declared(), "/filter").expect_err("refused");
            (e.code.as_str(), e.field.unwrap_or_default())
        };
        let cases = [
            (
                json!([{ "field": "owner", "op": "eq", "value": "x" }]),
                ("unsupported_option", "/filter/0/field"),
            ),
            (
                json!([{ "field": "year", "op": "ne", "value": 1 }]),
                ("unsupported_option", "/filter/0/op"),
            ),
            (
                json!([{ "field": "document_id", "op": "gt", "value": "a" }]),
                ("unsupported_option", "/filter/0/op"),
            ),
            (
                json!([{ "field": "draft", "op": "in", "value": [true] }]),
                ("unsupported_option", "/filter/0/op"),
            ),
            (
                json!([{ "field": "year", "op": "eq", "value": "2020" }]),
                ("validation_failed", "/filter/0/value"),
            ),
            (
                json!([{ "field": "pages", "op": "gte", "value": 1.5 }]),
                ("validation_failed", "/filter/0/value"),
            ),
            (
                json!([{ "field": "document_id", "op": "in", "value": [] }]),
                ("validation_failed", "/filter/0/value"),
            ),
            (
                json!([{ "field": "document_id", "op": "eq", "value": { "$ne": 1 } }]),
                ("validation_failed", "/filter/0/value"),
            ),
        ];
        for (v, want) in cases {
            let (code, field) = refused(v.clone());
            assert_eq!((code, field.as_str()), want, "{v}");
        }
        let many = json!(vec![
            json!({ "field": "draft", "op": "eq", "value": true });
            MAX_TERMS + 1
        ]);
        assert_eq!(refused(many).0, "validation_failed");
    }
}
