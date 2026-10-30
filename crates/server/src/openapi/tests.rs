//! The documents cover exactly the mounted API routes. Mounted routes are read from the router
//! sources (every `.route(` call), so a route added without an annotation fails here.

use std::collections::BTreeSet;

use super::*;

/// Every file that mounts routes.
const SOURCES: &[&str] = &[
    include_str!("../../../access/src/lib.rs"),
    include_str!("../../../releases/src/lib.rs"),
    include_str!("../../../resources/src/lib.rs"),
    include_str!("../openapi.rs"),
    include_str!("../main.rs"),
    include_str!("../health.rs"),
];

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

type Routes = BTreeSet<(String, String)>;

/// The argument text of a call starting at `open` (the index of its `(`), by paren depth.
/// Router sources keep string literals free of parentheses.
fn call_args(src: &str, open: usize) -> &str {
    let mut depth = 0usize;
    for (i, c) in src[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open + 1..open + i];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced route call");
}

fn mounted() -> Routes {
    let mut out = Routes::new();
    for src in SOURCES {
        for (at, _) in src.match_indices(".route(") {
            let args = call_args(src, at + ".route".len());
            let start = args.find('"').expect("route path literal") + 1;
            let end = start + args[start..].find('"').expect("closing quote");
            let literal = &args[start..end];
            // `format!(...)` paths use the router's `admin` and `app` prefixes and `{{id}}`.
            let path = if args[..start].contains("format!") {
                literal
                    .replace("{{", "\u{0}")
                    .replace("}}", "\u{1}")
                    .replace("{admin}", "/api/v1/admin")
                    .replace("{app}", "/_mw/api/v1")
                    .replace('\u{0}', "{")
                    .replace('\u{1}', "}")
            } else {
                literal.to_owned()
            };
            if !(path.starts_with("/api/v1/") || path.starts_with("/_mw/api/v1/")) {
                continue;
            }
            let rest = &args[end..];
            let bytes = rest.as_bytes();
            for m in METHODS {
                for (i, _) in rest.match_indices(&format!("{m}(")) {
                    let prev = i.checked_sub(1).map(|j| bytes[j]);
                    if !prev.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':') {
                        out.insert((m.to_string(), path.clone()));
                    }
                }
            }
        }
    }
    out
}

fn documented(doc: &openapi::OpenApi) -> Routes {
    let v = serde_json::to_value(doc).expect("document");
    let mut out = Routes::new();
    for (path, item) in v["paths"].as_object().expect("paths") {
        for m in METHODS {
            if item.get(*m).is_some() {
                out.insert((m.to_string(), path.clone()));
            }
        }
    }
    out
}

#[test]
fn every_mounted_api_route_is_documented_and_nothing_else() {
    let mounted = mounted();
    let app = documented(&app());
    let operator = documented(&operator());
    assert!(
        mounted.len() > 40,
        "the source scan found the routers: {mounted:?}"
    );
    assert!(app.iter().all(|(_, p)| p.starts_with("/_mw/api/v1/")), "{app:?}");
    assert!(
        operator.iter().all(|(_, p)| p.starts_with("/api/v1/")),
        "{operator:?}"
    );
    let all: Routes = app.union(&operator).cloned().collect();
    let missing: Vec<_> = mounted.difference(&all).collect();
    let extra: Vec<_> = all.difference(&mounted).collect();
    assert!(missing.is_empty(), "mounted but not documented: {missing:?}");
    assert!(extra.is_empty(), "documented but not mounted: {extra:?}");
}

#[test]
fn documents_carry_the_contract_shapes() {
    let app = serde_json::to_value(app()).expect("app document");
    let schemas = &app["components"]["schemas"];
    for name in [
        "GenerateBody",
        "ProviderOptions",
        "EmbedBody",
        "DecideBody",
        "ErrorBody",
    ] {
        assert!(schemas.get(name).is_some(), "{name} in {}", schemas);
    }
    let error = &schemas["ErrorDetail"]["properties"];
    assert!(
        error.get("field").is_some() && error.get("fix").is_some(),
        "{error}"
    );
}
