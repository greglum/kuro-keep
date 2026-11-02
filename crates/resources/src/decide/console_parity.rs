//! The console's decision-contract checks (console/src/management/decideContract.ts) copy this
//! module's save limits so most mistakes show before saving. This test reads that file's
//! constant block and fails when a copy drifts from the server.

use std::collections::HashMap;

use super::{contract, schema};

const CONSOLE: &str = include_str!("../../../../console/src/management/decideContract.ts");

/// `[export] const NAME = <value>;` lines: a product of integers (`16 * 1024`) or a list of
/// quoted strings.
fn console_constants() -> HashMap<&'static str, String> {
    CONSOLE
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("export ").unwrap_or(line);
            let (name, value) = rest.strip_prefix("const ")?.split_once(" = ")?;
            let value = value.strip_suffix(';')?;
            let normalized = if value.starts_with('[') {
                value.replace('\'', "\"")
            } else {
                let product: Option<u64> = value.split('*').map(|n| n.trim().parse::<u64>().ok()).product();
                product?.to_string()
            };
            Some((name, normalized))
        })
        .collect()
}

#[test]
fn console_decide_limits_match_the_server() {
    let c = console_constants();
    let expected = [
        ("MAX_LABELS", contract::MAX_LABELS.to_string()),
        ("MAX_LABEL_CHARS", contract::MAX_LABEL_CHARS.to_string()),
        ("DEFAULT_MAX_TOKENS", contract::DEFAULT_MAX_TOKENS.to_string()),
        ("MAX_MAX_TOKENS", contract::MAX_MAX_TOKENS.to_string()),
        ("MAX_SCHEMA_BYTES", schema::MAX_SCHEMA_BYTES.to_string()),
        ("MAX_DEPTH", schema::MAX_DEPTH.to_string()),
        ("MAX_PROPERTIES", schema::MAX_PROPERTIES.to_string()),
        ("MAX_ENUM", schema::MAX_ENUM.to_string()),
        ("MAX_DESCRIPTION", schema::MAX_DESCRIPTION.to_string()),
        (
            "TYPES",
            serde_json::to_string(schema::TYPES)
                .expect("types")
                .replace(',', ", "),
        ),
    ];
    for (name, server) in expected {
        assert_eq!(c.get(name), Some(&server), "console {name} must match the server");
    }
}
