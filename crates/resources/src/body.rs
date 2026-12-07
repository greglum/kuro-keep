//! App request bodies, parsed so that every refusal names its field. Every body struct denies
//! unknown fields, so an option outside the contract is `422 unsupported_option` at its JSON
//! pointer, never dropped; a type or missing-field failure is `422 validation_failed` with the
//! pointer. Serde's error text can quote a value, so it is never answered or logged; only its path
//! and the field name between its backticks are.

use kernel::{ApiError, ApiResult};
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_path_to_error::Segment;

/// Shown with an unknown option: where the caller finds what this resource accepts.
pub const OPTIONS_FIX: &str =
    "Remove this field; GET /_mw/api/v1/app lists the options each resource accepts (capabilities).";

/// Parse a body whose unknown keys are options the contract does not offer (`unsupported_option`).
pub fn parse<T: DeserializeOwned>(body: &[u8], what: &str) -> ApiResult<T> {
    parse_as(body, what, true)
}

/// Parse a body that takes no options: an unknown key is `validation_failed` (the SQL body and the
/// original vector search body, refused rather than silently dropped).
pub fn parse_plain<T: DeserializeOwned>(body: &[u8], what: &str) -> ApiResult<T> {
    parse_as(body, what, false)
}

fn parse_as<T: DeserializeOwned>(body: &[u8], what: &str, options: bool) -> ApiResult<T> {
    let value = serde_json::from_slice::<Strict>(body)
        .map_err(|_| {
            ApiError::validation(format!("invalid {what} body"))
                .fix("Send a JSON object body without repeated keys.")
        })?
        .0;
    if !value.is_object() {
        return Err(ApiError::validation(format!("invalid {what} body")).fix("Send a JSON object body."));
    }
    let mut track = serde_path_to_error::Track::new();
    let de = serde_path_to_error::Deserializer::new(&value, &mut track);
    T::deserialize(de).map_err(|e| {
        let message = e.to_string();
        let pointer = pointer_of::<T>(&value, track.path(), &message);
        if options && message.starts_with("unknown field `") {
            return ApiError::unsupported_option(pointer, OPTIONS_FIX);
        }
        ApiError::validation(format!("invalid {what} body"))
            .field(pointer)
            .fix("Fix the type or value of this field, or add it if it is required.")
    })
}

/// A JSON value that refuses a repeated object key (serde_json's `Value` keeps the last one,
/// which would silently drop the first).
struct Strict(Value);

impl<'de> serde::Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Strict;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Strict, E> {
                Ok(Strict(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Strict, E> {
                Ok(Strict(
                    serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number),
                ))
            }
            fn visit_str<E>(self, v: &str) -> Result<Strict, E> {
                Ok(Strict(Value::String(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Strict, E> {
                Ok(Strict(Value::String(v)))
            }
            fn visit_unit<E>(self) -> Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut out = Vec::new();
                while let Some(Strict(v)) = a.next_element()? {
                    out.push(v);
                }
                Ok(Strict(Value::Array(out)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut out = serde_json::Map::new();
                while let Some(k) = a.next_key::<String>()? {
                    let Strict(v) = a.next_value()?;
                    if out.insert(k, v).is_some() {
                        return Err(A::Error::custom("repeated key"));
                    }
                }
                Ok(Strict(Value::Object(out)))
            }
        }
        d.deserialize_any(V)
    }
}

/// RFC 6901 escaping of one reference token.
pub fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// The JSON pointer of a deserialization failure. A missing field, and an unknown field inside an
/// internally tagged enum (`thinking`), are reported at their parent by serde; the name (between
/// backticks in serde's message, a field name, never a value) is added. An unknown struct field's
/// path already ends at it, so a path ending at a key of the same name is either case
/// (`reported_inside` tells them apart).
fn pointer_of<T: DeserializeOwned>(value: &Value, path: serde_path_to_error::Path, message: &str) -> String {
    let mut out = render(&path);
    let at_end = |name: &str| matches!(path.iter().next_back(), Some(Segment::Map { key }) if key == name);
    let named = |prefix: &str| {
        message
            .strip_prefix(prefix)
            .and_then(|rest| rest.split('`').next())
    };
    let unknown =
        named("unknown field `").filter(|n| !at_end(n) || reported_inside::<T>(value, &out, n, message));
    if let Some(name) = named("missing field `").or(unknown) {
        out.push('/');
        out.push_str(&escape(name));
    }
    out
}

fn render(path: &serde_path_to_error::Path) -> String {
    let mut out = String::new();
    for seg in path.iter() {
        match seg {
            Segment::Seq { index } => out.push_str(&format!("/{index}")),
            Segment::Map { key } | Segment::Enum { variant: key } => {
                out.push('/');
                out.push_str(&escape(key));
            }
            Segment::Unknown => {}
        }
    }
    out
}

/// The unknown key `name` was found inside the object at `pointer` (a tagged enum reporting at
/// itself), not at `pointer` itself (a struct key the path ends at). Only when that object holds
/// a `name` key too can it be either; parsing again without the inner key changes the failure
/// only if the inner key was the one refused. An error path only, and rare.
fn reported_inside<T: DeserializeOwned>(value: &Value, pointer: &str, name: &str, message: &str) -> bool {
    let holds = |v: &Value| {
        v.pointer(pointer)
            .and_then(Value::as_object)
            .is_some_and(|o| o.contains_key(name))
    };
    if !holds(value) {
        return false;
    }
    let mut without = value.clone();
    if let Some(Value::Object(o)) = without.pointer_mut(pointer) {
        o.remove(name);
    }
    let mut track = serde_path_to_error::Track::new();
    match T::deserialize(serde_path_to_error::Deserializer::new(&without, &mut track)) {
        Ok(_) => true,
        Err(e) => e.to_string() != message || render(&track.path()) != pointer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Body {
        n: u32,
        inner: Option<Inner>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Inner {
        a: String,
    }

    fn err(body: &str) -> ApiError {
        parse::<Body>(body.as_bytes(), "test").expect_err("refused")
    }

    #[test]
    fn refusals_name_the_field() {
        let e = err(r#"{"n": 1, "temperature": 0.2}"#);
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("unsupported_option", Some("/temperature"))
        );
        let e = err(r#"{"n": 1, "inner": {"a": "x", "b/c": 1}}"#);
        assert_eq!(e.field.as_deref(), Some("/inner/b~1c"));
        let e = err(r#"{"n": "secret value"}"#);
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("validation_failed", Some("/n"))
        );
        assert!(
            !format!("{e:?}").contains("secret value"),
            "values are never echoed"
        );
        let e = err(r#"{"inner": {"a": "x"}}"#);
        assert_eq!(e.field.as_deref(), Some("/n"));
        let e = err(r#"{"n": 1, "inner": {}}"#);
        assert_eq!(e.field.as_deref(), Some("/inner/a"));
        assert_eq!(err("[1]").code.as_str(), "validation_failed");
        let e = err(r#"{"n": 1, "n": 2}"#);
        assert_eq!((e.code.as_str(), e.field.as_deref()), ("validation_failed", None));
        assert!(parse::<Body>(br#"{"n": 2}"#, "test").is_ok());
    }

    /// Every app route body denies unknown keys: an option route answers `unsupported_option` at
    /// the key's pointer, SQL and the original vector search answer `validation_failed`.
    #[test]
    fn every_route_body_refuses_an_unknown_key_at_its_pointer() {
        fn refusal<T: DeserializeOwned>(plain: bool, body: Value) -> (String, Option<String>) {
            let bytes = body.to_string();
            let r = if plain {
                parse_plain::<T>(bytes.as_bytes(), "t")
            } else {
                parse::<T>(bytes.as_bytes(), "t")
            };
            let e = r.err().expect("refused");
            (e.code.as_str().to_owned(), e.field)
        }
        let msg = serde_json::json!([{ "role": "user", "content": "x" }]);
        let thinking =
            serde_json::json!({ "anthropic": { "thinking": { "type": "disabled", "budget_tokens": 2048 } } });
        // An unknown key named like the tagged enum holding it, and an unknown struct key whose
        // value holds a key of its own name.
        let nested =
            serde_json::json!({ "anthropic": { "thinking": { "type": "disabled", "thinking": 1 } } });
        let cases = [
            (
                refusal::<crate::generate::GenerateBody>(
                    false,
                    serde_json::json!({ "messages": msg, "max_tokens": 1, "zz": 1 }),
                ),
                ("unsupported_option", "/zz"),
            ),
            (
                refusal::<crate::generate::GenerateBody>(
                    false,
                    serde_json::json!({ "messages": [{ "role": "user", "content": "x", "name": "a" }], "max_tokens": 1 }),
                ),
                ("unsupported_option", "/messages/0/name"),
            ),
            (
                refusal::<crate::generate::GenerateBody>(
                    false,
                    serde_json::json!({ "messages": msg, "max_tokens": 1, "provider_options": thinking }),
                ),
                (
                    "unsupported_option",
                    "/provider_options/anthropic/thinking/budget_tokens",
                ),
            ),
            (
                refusal::<crate::generate::GenerateBody>(
                    false,
                    serde_json::json!({ "messages": msg, "max_tokens": 1, "provider_options": nested }),
                ),
                (
                    "unsupported_option",
                    "/provider_options/anthropic/thinking/thinking",
                ),
            ),
            (
                refusal::<crate::generate::GenerateBody>(
                    false,
                    serde_json::json!({ "messages": msg, "max_tokens": 1, "zz": { "zz": 1 } }),
                ),
                ("unsupported_option", "/zz"),
            ),
            (
                refusal::<crate::embed::EmbedBody>(false, serde_json::json!({ "inputs": ["x"], "zz": 1 })),
                ("unsupported_option", "/zz"),
            ),
            (
                refusal::<crate::decide::DecideBody>(false, serde_json::json!({ "input": "x", "zz": 1 })),
                ("unsupported_option", "/zz"),
            ),
            (
                refusal::<crate::search::QueryBody>(
                    false,
                    serde_json::json!({ "corpus": "c", "query": "q", "k": 1,
                    "filter": [{ "field": "f", "op": "eq", "value": 1, "zz": 1 }] }),
                ),
                ("unsupported_option", "/filter/0/zz"),
            ),
            (
                refusal::<crate::app_api::SqlBody>(true, serde_json::json!({ "params": {}, "zz": 1 })),
                ("validation_failed", "/zz"),
            ),
            (
                refusal::<crate::search::SearchBody>(
                    true,
                    serde_json::json!({ "corpus": "c", "query": "q", "k": 1, "zz": 1 }),
                ),
                ("validation_failed", "/zz"),
            ),
            (
                refusal::<crate::threads::turn::TurnBody>(
                    false,
                    serde_json::json!({ "resource": "m", "content": "hi", "max_tokens": 16, "zz": 1 }),
                ),
                ("unsupported_option", "/zz"),
            ),
            (
                refusal::<crate::threads::CreateThreadBody>(
                    true,
                    serde_json::json!({ "title": "t", "zz": 1 }),
                ),
                ("validation_failed", "/zz"),
            ),
        ];
        for ((code, field), (want_code, want_field)) in cases {
            assert_eq!((code.as_str(), field.as_deref()), (want_code, Some(want_field)));
        }
    }
}
