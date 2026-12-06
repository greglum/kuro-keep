use serde_json::{Value, json};

use super::{
    ANNOTATIONS_TOO_LARGE, MAX_ANNOTATIONS_BYTES, SCHEMA_TOO_LARGE, TOO_MUCH, Work, check, check_annotations,
    check_within,
    decimal::{Dec, same},
    fits_expanded_bytes, validate_schema,
};

/// A value with its numbers kept exactly as written; `json!` would pass them through `f64` or `u64`.
fn raw(text: &str) -> Value {
    serde_json::from_str(text).expect("test JSON")
}

#[test]
fn arguments_are_checked_against_the_pinned_schema() {
    let schema = json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "minLength": 1, "maxLength": 4 },
            "n": { "type": "integer", "minimum": 1, "maximum": 3 },
            "mode": { "enum": ["a", "b"] },
            "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 2 },
        },
        "required": ["text"],
        "additionalProperties": false,
    });
    for (args, want) in [
        (json!({ "text": "ok", "n": 2, "mode": "a", "tags": ["x"] }), None),
        (json!({}), Some("arguments/text: required")),
        (json!({ "text": "" }), Some("arguments/text: too short")),
        (json!({ "text": "toolong" }), Some("arguments/text: too long")),
        (json!({ "text": 1 }), Some("arguments/text: must be string")),
        (
            json!({ "text": "a", "n": 1.5 }),
            Some("arguments/n: must be integer"),
        ),
        (json!({ "text": "a", "n": 9 }), Some("arguments/n: too large")),
        (
            json!({ "text": "a", "mode": "c" }),
            Some("arguments/mode: must be one of the allowed values"),
        ),
        (
            json!({ "text": "a", "tags": [1] }),
            Some("arguments/tags/0: must be string"),
        ),
        (
            json!({ "text": "a", "tags": ["1", "2", "3"] }),
            Some("arguments/tags: too many items"),
        ),
        (
            json!({ "text": "a", "x/y": 1 }),
            Some("arguments/x~1y: not an allowed field"),
        ),
    ] {
        assert_eq!(check(&schema, &args).err().as_deref(), want, "{args}");
    }
    assert!(
        check(&json!({ "maxLength": "4" }), &json!("x")).is_err(),
        "malformed schema refuses"
    );
}

#[test]
fn only_schemas_whose_every_keyword_is_checked_pass_validation() {
    let annotated = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema", "$id": "x", "$comment": "c",
        "title": "T", "description": "D", "default": {}, "examples": [{}], "deprecated": false,
        "type": ["object", "null"], "required": ["a"], "additionalProperties": { "type": "string" },
        "properties": { "a": { "readOnly": true, "writeOnly": false, "type": "array", "items": true,
                               "minItems": 0, "maxItems": 2, "enum": [[1]], "const": [1] },
                        "b": { "type": "number", "minimum": -1.5, "maximum": 1e3,
                               "minLength": 1, "maxLength": 2 } },
    });
    assert_eq!(validate_schema(&annotated), Ok(()));
    let draft7 = json!({ "properties": { "a": { "$schema": "http://json-schema.org/draft-07/schema#" } } });
    assert_eq!(validate_schema(&draft7), Ok(()));
    assert_eq!(
        validate_schema(&json!({ "$schema": "http://json-schema.org/draft-04/schema#" })),
        Err("inputSchema/$schema: this dialect is not supported".into()),
        "a declared dialect that reads the keywords differently is refused"
    );
    let unsupported = [
        "oneOf",
        "anyOf",
        "allOf",
        "not",
        "$ref",
        "$defs",
        "definitions",
        "pattern",
        "patternProperties",
        "if",
        "then",
        "else",
        "prefixItems",
        "contains",
        "uniqueItems",
        "multipleOf",
        "dependentRequired",
        "dependentSchemas",
        "dependencies",
        "format",
        "unevaluatedProperties",
        "unevaluatedItems",
        "minProperties",
        "maxProperties",
        "propertyNames",
        "exclusiveMinimum",
        "nullable",
    ];
    for k in unsupported {
        let mut top = json!({ "type": "object" });
        top[k] = json!(true);
        let mut item = json!({});
        item[k] = json!(true);
        let deep = json!({ "properties": { "a": { "items": item } } });
        let want = format!("inputSchema/properties/a/items/{k}: this keyword is not supported");
        assert!(validate_schema(&top).is_err(), "{k}");
        assert_eq!(validate_schema(&deep), Err(want.clone()), "{k}");
        assert_eq!(
            check(&deep, &json!({})),
            Err(format!("the tool schema cannot be checked ({want})")),
            "a call is refused too: {k}"
        );
    }
    for bad in [
        json!({ "type": ["string", 1] }),
        json!({ "type": ["string", "strng"] }),
        json!({ "type": [] }),
        json!({ "type": 7 }),
        json!({ "type": ["string", "string"] }),
        json!({ "$schema": 1 }),
        json!({ "$schema": "https://example.com/my-dialect" }),
        json!({ "items": { "$schema": "http://json-schema.org/draft-03/schema#" } }),
        json!({ "items": [{ "type": "string" }] }),
        json!({ "minLength": -1 }),
        json!({ "maxItems": 1.5 }),
        json!({ "minimum": "1" }),
        json!({ "required": [1] }),
        json!({ "properties": [] }),
        json!({ "enum": "a" }),
        json!({ "additionalProperties": 1 }),
        json!("object"),
    ] {
        assert!(validate_schema(&bad).is_err(), "{bad}");
        assert!(check(&bad, &json!(1)).is_err(), "{bad}");
    }
    let deep = (0..40).fold(json!({}), |s, _| json!({ "properties": { "a": s } }));
    assert!(validate_schema(&deep).is_err(), "schema depth is capped");
}

#[test]
fn numbers_compare_exactly_as_written() {
    let max = raw(r#"{ "type": "integer", "maximum": 9007199254740992 }"#);
    assert_eq!(check(&max, &raw("9007199254740992")), Ok(()));
    assert_eq!(
        check(&max, &raw("9007199254740993")).err().as_deref(),
        Some("arguments: too large"),
        "one above 2^53 is not rounded down"
    );
    let big = raw(r#"{ "type": "integer", "minimum": 18446744073709551616, "maximum": 1e40 }"#);
    for (arg, ok) in [
        ("18446744073709551616", true),
        ("18446744073709551615", false),
        ("123456789012345678901234567890", true),
        ("1e40", true),
        ("10000000000000000000000000000000000000001", false),
        ("1.8446744073709551617e19", true),
        ("1.84467440737095516165e19", false),
    ] {
        assert_eq!(check(&big, &raw(arg)).is_ok(), ok, "{arg}");
    }
    let int = json!({ "type": "integer" });
    for (arg, ok) in [
        ("1.0", true),
        ("1e2", true),
        ("-0", true),
        ("1.5", false),
        ("1e-1", false),
        ("12.5e1", true),
        ("1e99999999999999999999", false),
    ] {
        assert_eq!(check(&int, &raw(arg)).is_ok(), ok, "{arg}");
    }
    let neg = raw(r#"{ "minimum": -1e-400, "maximum": 0 }"#);
    assert!(check(&neg, &raw("-0.0")).is_ok());
    assert!(check(&neg, &raw("-1e-399")).is_err());
    assert!(
        check(&neg, &raw("1e-999999999")).is_err(),
        "a tiny positive is above 0"
    );
    assert!(check(&json!({ "enum": [1, "a"] }), &raw("1.00")).is_ok());
    assert!(check(&json!({ "const": { "n": [10] } }), &raw(r#"{ "n": [1e1] }"#)).is_ok());
    assert!(check(&json!({ "const": 1 }), &raw("1.0000000000000000000001")).is_err());
    assert!(Dec::parse("1.").is_none() && Dec::parse(".5").is_none() && Dec::parse("1e").is_none());
}

#[test]
fn every_argument_node_counts_even_where_the_schema_allows_anything() {
    let deep = (0..40).fold(json!(1), |v, _| json!({ "a": v }));
    let wide = Value::Array(vec![json!(0); 20_001]);
    for schema in [
        json!(true),
        json!({}),
        json!({ "type": "object" }),
        json!({ "type": "array" }),
    ] {
        for args in [&deep, &wide] {
            let refused = check(&schema, args);
            assert_eq!(
                refused.err().as_deref(),
                Some("arguments: too deeply nested or too large to check"),
                "{schema}"
            );
        }
    }
    let shallow = (0..30).fold(json!(1), |v, _| json!({ "a": v }));
    assert_eq!(check(&json!(true), &shallow), Ok(()));
}

#[test]
fn comparisons_count_toward_the_work_cap() {
    let schema = json!({ "type": "array", "items": { "enum": [[1, 2], [1, 3], "a"] } });
    let args = json!([[1, 3], "a"]);
    assert_eq!(check(&schema, &args), Ok(()));
    assert_eq!(
        check_within(&schema, &args, 8).err().as_deref(),
        Some(TOO_MUCH),
        "each enum value tried is paid for"
    );
    let object = json!({ "a".repeat(128): 1 });
    assert_eq!(same(&object, &object, &mut Work(5)), Err(TOO_MUCH.into()));
    assert_eq!(same(&object, &object, &mut Work(7)), Ok(true));

    let bounded = json!({ "type": "integer", "minimum": 0, "maximum": 9 });
    assert_eq!(
        check_within(&bounded, &json!(3), 2).err().as_deref(),
        Some(TOO_MUCH)
    );
}

#[test]
fn schemas_over_the_serialized_size_cap_are_rejected() {
    let max = 64 << 10;
    let fits = json!({ "type": "object", "description": "x".repeat(max - 40) });
    assert_eq!(validate_schema(&fits), Ok(()));

    let over_text = json!({ "type": "object", "description": "x".repeat(max) });
    let want = "inputSchema: exceeds the 64 KiB size limit";
    assert_eq!(validate_schema(&over_text), Err(want.into()));
    assert_eq!(
        check(&over_text, &json!({})),
        Err(format!("the tool schema cannot be checked ({want})"))
    );

    let expanded_number = raw(&format!(r#"{{"type":"number","minimum":1{}}}"#, "0".repeat(max)));
    assert_eq!(validate_schema(&expanded_number), Err(want.into()));
}

#[test]
fn numbers_count_as_postgres_writes_them_out() {
    let max = MAX_ANNOTATIONS_BYTES;
    // Huge exponents of either sign, alone or summed over several fields.
    for text in [
        r#"1e70000"#,
        r#"-1e-9000"#,
        r#"{"a":1e5000,"b":1e5000}"#,
        r#"[1E+9000]"#,
    ] {
        assert!(!fits_expanded_bytes(&raw(text), max), "{text}");
    }
    // An exponent that does not fit an `i64` can never fit.
    assert!(!fits_expanded_bytes(&raw("1e99999999999999999999"), max));
    // Ordinary scientific notation stays well under the cap.
    for text in [r#"{"a":1e40}"#, r#"{"a":-1e-400,"b":[1.5e10,2E-5]}"#] {
        assert!(fits_expanded_bytes(&raw(text), max), "{text}");
    }
}

#[test]
fn the_size_boundary_is_exact() {
    // Compact JSON: `{"d":"…"}` is 8 bytes plus the text.
    let text = |n: usize| json!({ "d": "x".repeat(n) });
    assert!(fits_expanded_bytes(&text(92), 100));
    assert!(!fits_expanded_bytes(&text(93), 100));
    // `[1e100]` is 7 bytes compact and 103 once the number is written out as 101 digits.
    let exp = raw("[1e100]");
    assert!(fits_expanded_bytes(&exp, 103));
    assert!(!fits_expanded_bytes(&exp, 102));
    // Exact lengths of PostgreSQL's `numeric` output, each inside brackets. The compact text keeps
    // `+` after `e`, so `1.50e2` and `0e1000` are 9 bytes and do not grow.
    for (text, fits, len) in [
        ("[-1e-400]", true, 405),
        ("[0.001e-10]", true, 17),
        ("[0e-10]", true, 14),
        ("[-0e-10]", true, 14),
        ("[1.50e2]", true, 9),
        ("[0e1000]", true, 9),
    ] {
        let v = raw(text);
        assert!(fits_expanded_bytes(&v, len), "{text} fits {len}");
        assert_eq!(fits_expanded_bytes(&v, len - 1), !fits, "{text} fits {}", len - 1);
    }
}

#[test]
fn a_value_too_large_or_deep_to_count_does_not_fit() {
    let wide = Value::Array(vec![Value::Null; 20_000]);
    assert!(!fits_expanded_bytes(&wide, 1 << 20));
    let deep = (0..40).fold(json!(1), |v, _| json!([v]));
    assert!(!fits_expanded_bytes(&deep, 1 << 20));
}

#[test]
fn annotations_over_their_cap_are_rejected() {
    assert_eq!(check_annotations(&json!({ "readOnlyHint": true })), Ok(()));
    let long = json!({ "title": "x".repeat(MAX_ANNOTATIONS_BYTES) });
    assert_eq!(check_annotations(&long), Err(ANNOTATIONS_TOO_LARGE.into()));
    let expanded = raw(r#"{"a":1e9000}"#);
    assert_eq!(check_annotations(&expanded), Err(ANNOTATIONS_TOO_LARGE.into()));
}

#[test]
fn a_schema_whose_expanded_size_is_exactly_the_cap_passes() {
    // `1e+40` (5 bytes) writes out as 41 digits, so the filler is sized to land on 65,536 bytes exactly.
    let make = |n: usize| {
        raw(&format!(
            r#"{{"type":"number","minimum":1e40,"description":"{}"}}"#,
            "x".repeat(n)
        ))
    };
    let base = serde_json::to_string(&make(0)).expect("json").len() + 36;
    let fit = make((64 << 10) - base);
    assert_eq!(validate_schema(&fit), Ok(()));
    assert_eq!(
        validate_schema(&make((64 << 10) - base + 1)),
        Err(SCHEMA_TOO_LARGE.into())
    );
}
