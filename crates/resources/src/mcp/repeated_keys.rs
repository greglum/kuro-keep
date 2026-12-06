//! Repeated JSON keys in an MCP message envelope.
//!
//! `serde_json::Value` keeps the last copy of a repeated key, so a body with two `id`, `params`,
//! or `_meta` members would be read differently by a parser that keeps the first. The old typed
//! parser refused only a repeated `jsonrpc`, `id`, `method`, or `params`; this check refuses any
//! repeated key in the envelope and in each object along one path of members below it: for a
//! request `params` and `params._meta`. Deeper values, such as tool arguments, are not checked.

use std::{collections::HashSet, fmt};

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

/// True when the request object, its `params` object, or `params._meta` repeats a key. `raw`
/// must already parse as a JSON object.
pub(super) fn has_repeated_key(raw: &str) -> bool {
    repeats_along(raw, &["params", "_meta"])
}

/// True when the object `raw`, or any object reached from it by following `path` one member at a
/// time, repeats a key. The walk stops quietly where a member is missing or not an object. Text
/// that is not a JSON object counts as repeating.
pub(crate) fn repeats_along(raw: &str, path: &[&'static str]) -> bool {
    let mut level = raw;
    for child in path.iter().copied().map(Some).chain([None]) {
        let mut de = serde_json::Deserializer::from_str(level);
        match (UniqueKeys { child }).deserialize(&mut de) {
            Err(_) => return true,
            Ok(Some(next)) if next.trim_start().starts_with('{') => level = next,
            Ok(_) => return false,
        }
    }
    false
}

/// Reads one JSON object, failing on a repeated key, and returns the raw text of `child`.
struct UniqueKeys {
    child: Option<&'static str>,
}

impl<'de> DeserializeSeed<'de> for UniqueKeys {
    type Value = Option<&'de str>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Option<&'de str>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object without repeated keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut seen = HashSet::new();
        let mut found = None;
        while let Some(key) = map.next_key::<String>()? {
            if self.child == Some(key.as_str()) {
                found = Some(map.next_value::<&'de RawValue>()?.get());
            } else {
                map.next_value::<IgnoredAny>()?;
            }
            if !seen.insert(key) {
                return Err(de::Error::custom("repeated key"));
            }
        }
        Ok(found)
    }
}
