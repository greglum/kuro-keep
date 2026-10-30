//! App request bodies, parsed so that every refusal names its field. Two passes: the body's keys
//! are checked against the contract's key tree first (an option outside it is
//! `422 unsupported_option` at its JSON pointer, never dropped), then the body is deserialized,
//! and a type or missing-field failure is `422 validation_failed` with the pointer. Serde's error
//! text can quote a value, so it is never answered or logged; only its path is.

use kernel::{ApiError, ApiResult};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// The keys a body may carry. `Any` stops the key check (the typed parse still applies).
pub enum Keys {
    Any,
    Obj(&'static [(&'static str, Keys)]),
}

/// Shown with an unknown option: where the caller finds what this resource accepts.
pub const OPTIONS_FIX: &str =
    "Remove this field; GET /_mw/api/v1/app lists the options each resource accepts (capabilities).";

/// Parse `body` as `T` after checking its keys against `keys`.
pub fn parse<T: DeserializeOwned>(body: &[u8], keys: &Keys, what: &str) -> ApiResult<T> {
    let value = serde_json::from_slice::<Strict>(body)
        .map_err(|_| {
            ApiError::validation(format!("invalid {what} body"))
                .fix("Send a JSON object body without repeated keys.")
        })?
        .0;
    if !value.is_object() {
        return Err(ApiError::validation(format!("invalid {what} body")).fix("Send a JSON object body."));
    }
    check_keys(&value, keys, "")?;
    let mut track = serde_path_to_error::Track::new();
    let de = serde_path_to_error::Deserializer::new(value, &mut track);
    T::deserialize(de).map_err(|e| {
        let pointer = pointer_of(track.path(), &e.to_string());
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

fn check_keys(v: &Value, keys: &Keys, at: &str) -> ApiResult<()> {
    let (Keys::Obj(known), Some(obj)) = (keys, v.as_object()) else {
        return Ok(());
    };
    for (k, child) in obj {
        let path = format!("{at}/{}", escape(k));
        match known.iter().find(|(name, _)| name == k) {
            Some((_, sub)) => check_keys(child, sub, &path)?,
            None => return Err(ApiError::unsupported_option(path, OPTIONS_FIX)),
        }
    }
    Ok(())
}

/// RFC 6901 escaping of one reference token.
pub fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// The JSON pointer of a deserialization failure. A missing field is reported at its parent by
/// serde; its name (between backticks in serde's message, a field name, never a value) is added.
fn pointer_of(path: serde_path_to_error::Path, message: &str) -> String {
    use serde_path_to_error::Segment;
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
    if let Some(rest) = message.strip_prefix("missing field `")
        && let Some(name) = rest.split('`').next()
    {
        out.push('/');
        out.push_str(&escape(name));
    }
    out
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

    const KEYS: Keys = Keys::Obj(&[("n", Keys::Any), ("inner", Keys::Obj(&[("a", Keys::Any)]))]);

    fn err(body: &str) -> ApiError {
        parse::<Body>(body.as_bytes(), &KEYS, "test").expect_err("refused")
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
        assert!(parse::<Body>(br#"{"n": 2}"#, &KEYS, "test").is_ok());
    }
}
