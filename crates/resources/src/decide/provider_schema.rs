//! The copies of a decision schema sent to providers with native structured output. The
//! middleware always holds the answer to the full stored schema (`schema::valid`); these copies
//! only drop what a provider does not support, so the provider's decoding never sees a keyword
//! it would refuse. Each walk follows the schema's structure: a node's own keywords, its
//! `properties` values and its `items`. Property names and `enum` members are never rewritten.

use serde_json::{Map, Value};

/// Apply `f` to every schema node: the root, each `properties` value and each `items`.
fn rewrite(node: &Value, f: &impl Fn(&mut Map<String, Value>)) -> Value {
    let Some(m) = node.as_object() else {
        return node.clone();
    };
    let mut m = m.clone();
    f(&mut m);
    if let Some(Value::Object(props)) = m.get_mut("properties") {
        for sub in props.values_mut() {
            *sub = rewrite(sub, f);
        }
    }
    if let Some(items) = m.get_mut("items") {
        *items = rewrite(items, f);
    }
    Value::Object(m)
}

/// A copy without the `maxLength` keyword. Neither OpenAI's Structured Outputs nor Gemini's
/// `responseJsonSchema` lists it as supported (DECISIONS.md); the middleware enforces it.
pub fn without_max_length(schema: &Value) -> Value {
    rewrite(schema, &|m| {
        m.remove("maxLength");
    })
}

/// Gemini's copy: `enum` kept only on `string`, `number` and `integer` nodes, the types its
/// structured output documents it for (DECISIONS.md). The middleware still enforces the rest.
pub fn for_gemini(schema: &Value) -> Value {
    rewrite(schema, &|m| {
        let scalar = matches!(
            m.get("type").and_then(Value::as_str),
            Some("string" | "number" | "integer")
        );
        if !scalar {
            m.remove("enum");
        }
    })
}

/// Whether any schema node declares `maxLength` (at keyword positions only; never property names
/// or enum members). Used by `/v1/chat/completions` to fail closed rather than dropping it.
pub fn has_max_length(schema: &Value) -> bool {
    let Some(m) = schema.as_object() else {
        return false;
    };
    if m.contains_key("maxLength") {
        return true;
    }
    if let Some(Value::Object(props)) = m.get("properties")
        && props.values().any(has_max_length)
    {
        return true;
    }
    m.get("items").is_some_and(has_max_length)
}

/// Whether any schema node declares `enum` on a non-scalar type (anything other than `string`,
/// `number`, or `integer`). Gemini structured output documents `enum` only for those three types.
pub fn has_non_scalar_enum(schema: &Value) -> bool {
    let Some(m) = schema.as_object() else {
        return false;
    };
    let scalar = matches!(
        m.get("type").and_then(Value::as_str),
        Some("string" | "number" | "integer")
    );
    if m.contains_key("enum") && !scalar {
        return true;
    }
    if let Some(Value::Object(props)) = m.get("properties")
        && props.values().any(has_non_scalar_enum)
    {
        return true;
    }
    m.get("items").is_some_and(has_non_scalar_enum)
}

/// Whether OpenAI's strict structured output accepts the schema: every object closed, with
/// every declared property required, and every array declaring its `items`.
pub fn strict_eligible(schema: &Value) -> bool {
    match schema["type"].as_str() {
        Some("object") => {
            let props = schema["properties"].as_object();
            let required: Vec<&str> = schema["required"]
                .as_array()
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            schema["additionalProperties"] == Value::Bool(false)
                && props.is_none_or(|p| p.len() == required.len() && p.values().all(strict_eligible))
        }
        Some("array") => schema.get("items").is_some_and(strict_eligible),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn closed(props: Value, required: Value) -> Value {
        json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
    }

    #[test]
    fn strict_needs_closed_required_objects_and_array_items() {
        let ok = closed(json!({ "a": { "type": "string", "maxLength": 3 } }), json!(["a"]));
        assert!(strict_eligible(&ok));
        assert!(!strict_eligible(&json!({ "type": "object" })), "not closed");
        let optional = closed(json!({ "a": { "type": "string" } }), json!([]));
        assert!(!strict_eligible(&optional), "optional property");
        let bare = closed(json!({ "a": { "type": "array" } }), json!(["a"]));
        assert!(!strict_eligible(&bare), "array without items");
        let typed = closed(
            json!({ "a": { "type": "array", "items": { "type": "string" } } }),
            json!(["a"]),
        );
        assert!(strict_eligible(&typed));
    }

    #[test]
    fn max_length_goes_only_at_keyword_positions() {
        let s = closed(
            json!({
                "maxLength": { "type": "string", "maxLength": 4 },
                "tags": { "type": "array", "items": { "type": "string", "maxLength": 2 } },
                "pick": { "type": "object", "enum": [{ "maxLength": 1 }] },
            }),
            json!(["maxLength", "tags", "pick"]),
        );
        let out = without_max_length(&s);
        assert_eq!(
            out["properties"]["maxLength"],
            json!({ "type": "string" }),
            "the property survives"
        );
        assert_eq!(out["properties"]["tags"]["items"], json!({ "type": "string" }));
        assert_eq!(
            out["properties"]["pick"]["enum"],
            json!([{ "maxLength": 1 }]),
            "enum members untouched"
        );
    }

    #[test]
    fn gemini_keeps_enum_on_strings_and_numbers_only() {
        let s = closed(
            json!({
                "label": { "type": "string", "enum": ["a", "b"] },
                "n": { "type": "integer", "enum": [1, 2] },
                "flag": { "type": "boolean", "enum": [true] },
                "obj": { "type": "object", "enum": [{}] },
            }),
            json!(["label", "n", "flag", "obj"]),
        );
        let out = for_gemini(&s);
        assert_eq!(out["properties"]["label"]["enum"], json!(["a", "b"]));
        assert_eq!(out["properties"]["n"]["enum"], json!([1, 2]));
        assert!(out["properties"]["flag"].get("enum").is_none());
        assert!(out["properties"]["obj"].get("enum").is_none());
    }
}
