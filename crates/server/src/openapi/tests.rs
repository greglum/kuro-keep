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
const ALL_ROUTE_METHODS: &[&str] = &[
    "get", "post", "put", "patch", "delete", "head", "options", "trace", "any", "on",
];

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

fn scan_routes(api_only: bool) -> Routes {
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
            let is_api = path.starts_with("/api/v1/") || path.starts_with("/_mw/api/v1/");
            if api_only != is_api {
                continue;
            }
            let rest = &args[end..];
            let bytes = rest.as_bytes();
            let mut found_any = false;
            for m in ALL_ROUTE_METHODS {
                for (i, _) in rest.match_indices(&format!("{m}(")) {
                    let prev = i.checked_sub(1).map(|j| bytes[j]);
                    if !prev.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':') {
                        out.insert((m.to_string(), path.clone()));
                        found_any = true;
                    }
                }
            }
            assert!(
                found_any,
                "unrecognized route handler registration for {path}: {rest}"
            );
        }
        if !api_only {
            for marker in [".fallback(", ".fallback_service("] {
                for _ in src.match_indices(marker) {
                    out.insert(("fallback".to_owned(), "*".to_owned()));
                }
            }
        }
    }
    out
}

fn mounted() -> Routes {
    scan_routes(true)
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

#[test]
fn every_non_openapi_mounted_route_is_accounted_for() {
    let actual = scan_routes(false);
    let expected: Routes = [
        ("get", "/auth/login"),
        ("get", "/auth/callback"),
        ("post", "/auth/logout"),
        ("get", "/_mw/auth/login"),
        ("get", "/_mw/auth/callback"),
        ("post", "/_mw/auth/logout"),
        ("get", "/healthz"),
        ("get", "/readyz"),
        ("get", "/v1/models"),
        ("get", "/v1/models/{model}"),
        ("post", "/v1/chat/completions"),
        ("post", "/v1/embeddings"),
        ("post", "/v1/messages"),
        ("post", "/v1/messages/count_tokens"),
        ("post", "/v1/responses"),
        ("get", "/v1/responses/{id}"),
        ("delete", "/v1/responses/{id}"),
        ("post", "/mcp"),
        ("fallback", "*"),
    ]
    .into_iter()
    .map(|(m, p)| (m.to_owned(), p.to_owned()))
    .collect();
    let missing: Vec<_> = expected.difference(&actual).collect();
    let extra: Vec<_> = actual.difference(&expected).collect();
    assert!(
        missing.is_empty(),
        "expected non-OpenAPI routes missing: {missing:?}"
    );
    assert!(
        extra.is_empty(),
        "unaccounted non-OpenAPI routes mounted: {extra:?}"
    );

    for (_, path) in &actual {
        if path.starts_with("/v1/") || path == "/mcp" {
            let probe = path.replace("{model}", "m1").replace("{id}", "r1");
            let expected_surface = if path == "/v1/messages" || path.starts_with("/v1/messages/") {
                kernel::api_key::GatewaySurface::Anthropic
            } else if path == "/mcp" {
                kernel::api_key::GatewaySurface::Mcp
            } else {
                kernel::api_key::GatewaySurface::OpenAi
            };
            assert_eq!(
                kernel::api_key::classify_path(&probe),
                Some(expected_surface),
                "gateway route {path} must classify as {expected_surface:?}"
            );
        }
    }
}

#[test]
fn committed_operator_openapi_matches_live_document() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi-operator.json");
    let live = serde_json::to_value(super::operator()).expect("operator openapi");
    if std::env::var("UPDATE_OPENAPI").ok().as_deref() == Some("1") {
        let mut rendered = serde_json::to_string_pretty(&live).expect("pretty openapi");
        rendered.push('\n');
        std::fs::write(&path, rendered).expect("write docs/openapi-operator.json");
    }
    let committed_raw = std::fs::read_to_string(&path).expect("read docs/openapi-operator.json");
    let committed: serde_json::Value =
        serde_json::from_str(&committed_raw).expect("parse docs/openapi-operator.json");
    assert_eq!(
        committed, live,
        "docs/openapi-operator.json is out of date; regenerate with UPDATE_OPENAPI=1 cargo test -p server committed_operator_openapi_matches_live_document"
    );
}

#[test]
fn operator_bearer_allowlist_and_cookie_only_partition_documented_routes() {
    use axum::http::Method;
    use kernel::context::OperatorScope;

    let doc = documented(&operator());
    let cookie_only: Routes = [
        ("delete", "/api/v1/admin/budgets/{app}/principals/{principal_id}"),
        ("delete", "/api/v1/admin/corpus-grants"),
        ("delete", "/api/v1/admin/grants"),
        ("delete", "/api/v1/admin/groups/{id}"),
        ("delete", "/api/v1/admin/groups/{id}/members/{principal_id}"),
        ("delete", "/api/v1/admin/guardrails/{id}"),
        ("delete", "/api/v1/admin/mcp-upstreams/{id}"),
        ("delete", "/api/v1/admin/mcp-upstreams/{id}/grants"),
        ("delete", "/api/v1/admin/prompts/{id}"),
        (
            "delete",
            "/api/v1/admin/resources/{id}/documents/{corpus}/{document_id}",
        ),
        ("delete", "/api/v1/admin/routes/{id}"),
        ("get", "/api/v1/admin/budgets/{app}/principals"),
        ("get", "/api/v1/admin/corpus-grants"),
        ("get", "/api/v1/admin/grants"),
        ("get", "/api/v1/admin/groups"),
        ("get", "/api/v1/admin/groups/{id}/members"),
        ("get", "/api/v1/admin/guardrails/hits"),
        ("get", "/api/v1/admin/mcp-upstreams/{id}/grants"),
        ("get", "/api/v1/admin/mcp-upstreams/{id}/tools"),
        ("get", "/api/v1/admin/operator-tokens"),
        ("get", "/api/v1/admin/principals"),
        ("get", "/api/v1/admin/prompts/{id}"),
        ("get", "/api/v1/admin/resources/{id}/capabilities"),
        ("get", "/api/v1/admin/resources/{id}/corpora"),
        ("get", "/api/v1/admin/resources/{id}/documents"),
        ("get", "/api/v1/admin/resources/{id}/schema"),
        ("patch", "/api/v1/admin/apps/{app}"),
        ("patch", "/api/v1/admin/connections/{id}"),
        ("patch", "/api/v1/admin/groups/{id}"),
        ("patch", "/api/v1/admin/guardrails/{id}"),
        ("patch", "/api/v1/admin/mcp-upstreams/{id}"),
        ("patch", "/api/v1/admin/mcp-upstreams/{id}/tools/{tool}"),
        ("patch", "/api/v1/admin/principals/{id}"),
        ("patch", "/api/v1/admin/prompts/{id}"),
        ("patch", "/api/v1/admin/resources/{id}"),
        ("patch", "/api/v1/admin/routes/{id}"),
        ("post", "/api/v1/admin/api-keys"),
        ("post", "/api/v1/admin/apps"),
        ("post", "/api/v1/admin/audit/export"),
        ("post", "/api/v1/admin/connections"),
        ("post", "/api/v1/admin/corpus-grants"),
        ("post", "/api/v1/admin/grants"),
        ("post", "/api/v1/admin/groups"),
        ("post", "/api/v1/admin/groups/{id}/members"),
        ("post", "/api/v1/admin/guardrails"),
        ("post", "/api/v1/admin/guardrails/evaluate"),
        ("post", "/api/v1/admin/mcp-upstreams"),
        ("post", "/api/v1/admin/mcp-upstreams/{id}/approve-tools"),
        ("post", "/api/v1/admin/mcp-upstreams/{id}/discover"),
        ("post", "/api/v1/admin/mcp-upstreams/{id}/grants"),
        ("post", "/api/v1/admin/mcp-upstreams/{id}/sync"),
        ("post", "/api/v1/admin/operator-tokens"),
        ("post", "/api/v1/admin/operator-tokens/{id}/revoke"),
        ("post", "/api/v1/admin/previews"),
        ("post", "/api/v1/admin/principals/{id}/disable"),
        ("post", "/api/v1/admin/principals/{id}/enable"),
        ("post", "/api/v1/admin/prompts"),
        ("post", "/api/v1/admin/prompts/{id}/render"),
        ("post", "/api/v1/admin/requests/export"),
        ("post", "/api/v1/admin/resources"),
        ("post", "/api/v1/admin/resources/{id}/documents"),
        ("post", "/api/v1/admin/resources/{id}/dry-run"),
        ("post", "/api/v1/admin/resources/{id}/revisions"),
        ("post", "/api/v1/admin/routes"),
        ("put", "/api/v1/admin/budgets/{app}"),
        ("put", "/api/v1/admin/budgets/{app}/principals/{principal_id}"),
        ("put", "/api/v1/admin/prompts/{id}"),
    ]
    .into_iter()
    .map(|(m, p)| (m.to_owned(), p.to_owned()))
    .collect();

    let mut bearer_routes = Routes::new();
    for rule in access::ROUTE_RULES {
        let key = (rule.method.to_ascii_lowercase(), rule.template.to_owned());
        assert!(
            bearer_routes.insert(key.clone()),
            "duplicate ROUTE_RULES entry: {key:?}"
        );
        assert!(
            doc.contains(&key),
            "ROUTE_RULES entry missing from operator OpenAPI (typo or removed route?): {key:?}"
        );
    }

    let overlap: Vec<_> = bearer_routes.intersection(&cookie_only).collect();
    assert!(
        overlap.is_empty(),
        "routes in both ROUTE_RULES and cookie_only: {overlap:?}"
    );

    let partition: Routes = bearer_routes.union(&cookie_only).cloned().collect();
    let unclassified: Vec<_> = doc.difference(&partition).collect();
    let stale_cookie: Vec<_> = cookie_only.difference(&doc).collect();
    assert!(
        unclassified.is_empty(),
        "new operator OpenAPI routes must be classified in ROUTE_RULES or cookie_only: {unclassified:?}"
    );
    assert!(
        stale_cookie.is_empty(),
        "stale entries in cookie_only no longer in OpenAPI: {stale_cookie:?}"
    );

    let fill = |tpl: &str, seg: &str| {
        let mut out = String::new();
        let mut rest = tpl;
        while let Some(open) = rest.find('{') {
            let close = open + rest[open..].find('}').expect("closing brace");
            out.push_str(&rest[..open]);
            out.push_str(seg);
            rest = &rest[close + 1..];
        }
        out.push_str(rest);
        out
    };

    let long_seg = "a".repeat(129);
    for rule in access::ROUTE_RULES {
        let method = Method::from_bytes(rule.method.as_bytes()).expect("valid method");
        let concrete = fill(rule.template, "valid-1");
        assert!(!access::route_allowed(&method, &concrete, &[]));
        assert!(access::route_allowed(&method, &concrete, &OperatorScope::ALL));
        if rule.template.contains('{') {
            for bad in [
                ".",
                "..",
                "%2e%2e",
                "%252e%252e",
                "..%2fbad",
                "id%00",
                "",
                &long_seg,
            ] {
                let path = fill(rule.template, bad);
                assert!(
                    !access::route_allowed(&method, &path, &OperatorScope::ALL),
                    "expected rejection for {method} {path}"
                );
            }
        }
    }
    for (m, tpl) in &cookie_only {
        let method = Method::from_bytes(m.to_ascii_uppercase().as_bytes()).expect("valid method");
        let concrete = fill(tpl, "valid-1");
        assert!(
            !access::route_allowed(&method, &concrete, &OperatorScope::ALL),
            "cookie-only route unexpectedly allowed for bearer tokens: {m} {tpl}"
        );
    }
}
