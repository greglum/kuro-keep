use std::collections::BTreeSet;

use axum::http::StatusCode;
use kernel::context::OperatorScope;
use serde_json::json;
use sqlx::types::Uuid;

use super::env;

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

fn operator_routes() -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for doc in [
        access::openapi::operator(),
        resources::openapi::operator(),
        releases::openapi::operator(),
    ] {
        let v = serde_json::to_value(doc).expect("document");
        for (path, item) in v["paths"].as_object().expect("paths") {
            for m in METHODS {
                if item.get(*m).is_some() {
                    out.insert(((*m).to_owned(), path.clone()));
                }
            }
        }
    }
    out.insert(("get".to_owned(), "/api/v1/admin/openapi.json".to_owned()));
    out
}

fn concrete(template: &str, app: &str) -> String {
    let id = Uuid::now_v7().to_string();
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let close = open + rest[open..].find('}').expect("closing brace");
        out.push_str(&rest[..open]);
        out.push_str(if &rest[open + 1..close] == "app" { app } else { &id });
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

fn expected_allowed(scope: OperatorScope, method: &str, template: &str) -> bool {
    if (method, template) == ("post", "/api/v1/admin/operator-tokens/revoke-self") {
        return true;
    }
    match scope {
        OperatorScope::AdminRead => {
            method == "get"
                && matches!(
                    template,
                    "/api/v1/me"
                        | "/api/v1/admin/overview"
                        | "/api/v1/admin/requests"
                        | "/api/v1/admin/requests/{id}"
                        | "/api/v1/admin/operations"
                        | "/api/v1/admin/usage"
                        | "/api/v1/admin/usage/breakdown"
                        | "/api/v1/admin/budgets/{app}"
                        | "/api/v1/admin/apps"
                        | "/api/v1/admin/apps/{app}/releases"
                        | "/api/v1/admin/resources"
                        | "/api/v1/admin/connections"
                        | "/api/v1/admin/routes"
                        | "/api/v1/admin/prompts"
                        | "/api/v1/admin/api-keys"
                        | "/api/v1/admin/guardrails"
                        | "/api/v1/admin/guardrails/locks"
                        | "/api/v1/admin/mcp-upstreams"
                        | "/api/v1/admin/audit"
                        | "/api/v1/admin/openapi.json"
                )
        }
        OperatorScope::MetricsScrape => (method, template) == ("get", "/api/v1/admin/metrics"),
        OperatorScope::ReleasesPublish => matches!(
            (method, template),
            ("get", "/api/v1/admin/apps/{app}/releases")
                | ("post", "/api/v1/admin/apps/{app}/releases")
                | ("post", "/api/v1/admin/apps/{app}/activate")
                | ("post", "/api/v1/admin/apps/{app}/releases/{release}/retire")
        ),
        OperatorScope::AdminOps => matches!(
            (method, template),
            ("post", "/api/v1/admin/operations/{id}/reconcile")
                | ("post", "/api/v1/admin/connections/{id}/test")
                | ("delete", "/api/v1/admin/guardrails/locks/{id}")
                | ("post", "/api/v1/admin/api-keys/{id}/revoke")
        ),
    }
}

#[tokio::test]
async fn operator_token_full_route_matrix_and_scope_isolation() {
    let suffix = format!("m{}", &Uuid::new_v4().simple().to_string()[..8]);
    let e = env(&suffix).await;
    let op_id = e.principal("op-matrix", true).await;
    let cookie = e.cookie_login(op_id).await;
    sqlx::query("INSERT INTO apps (id, display_name) VALUES ('app1', 'App One')")
        .execute(&e.kernel.db)
        .await
        .expect("app");

    let tok_all = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-matrix",
        "all-scopes",
        &OperatorScope::ALL,
        8,
    )
    .await
    .expect("mint all");
    let tok_read = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-matrix",
        "read-only",
        &[OperatorScope::AdminRead],
        8,
    )
    .await
    .expect("mint read");
    let tok_metrics = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-matrix",
        "metrics-only",
        &[OperatorScope::MetricsScrape],
        8,
    )
    .await
    .expect("mint metrics");
    let tok_releases = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-matrix",
        "releases-only",
        &[OperatorScope::ReleasesPublish],
        8,
    )
    .await
    .expect("mint releases");
    let tok_ops = access::mint_operator_token(
        &e.kernel,
        "http://127.0.0.1:9",
        "op-matrix",
        "ops-only",
        &[OperatorScope::AdminOps],
        8,
    )
    .await
    .expect("mint ops");

    let routes = operator_routes();
    assert!(routes.len() > 40, "expected full route matrix: {routes:?}");

    let mut wrong = Vec::new();
    for (method, template) in &routes {
        if (method.as_str(), template.as_str()) == ("post", "/api/v1/admin/operator-tokens/revoke-self") {
            continue;
        }
        let path = concrete(template, "app1");

        let any_allowed = OperatorScope::ALL
            .iter()
            .any(|s| expected_allowed(*s, method, template));
        let (st, body) = e.call_bearer(&e.mgmt_host, &tok_all.token, method, &path).await;
        if any_allowed && matches!(st, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            wrong.push(format!("all allowed {method} {template}: {st} {body}"));
        } else if !any_allowed && st != StatusCode::FORBIDDEN {
            wrong.push(format!("all unlisted {method} {template}: {st} {body}"));
        }

        for (label, tok, scope) in [
            ("admin.read", &tok_read.token, OperatorScope::AdminRead),
            ("metrics.scrape", &tok_metrics.token, OperatorScope::MetricsScrape),
            (
                "releases.publish",
                &tok_releases.token,
                OperatorScope::ReleasesPublish,
            ),
            ("admin.ops", &tok_ops.token, OperatorScope::AdminOps),
        ] {
            let allow = expected_allowed(scope, method, template);
            let (st, body) = e.call_bearer(&e.mgmt_host, tok, method, &path).await;
            if allow && matches!(st, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                wrong.push(format!("{label} allowed {method} {template}: {st} {body}"));
            } else if !allow && st != StatusCode::FORBIDDEN {
                wrong.push(format!("{label} denied {method} {template}: {st} {body}"));
            }
        }
    }
    assert!(wrong.is_empty(), "route matrix failures:\n{}", wrong.join("\n"));

    // Verify /api/v1/me auth_mode fields for cookie vs operator_token.
    let (st_cookie, me_cookie) = e.call_cookie(&cookie, "get", "/api/v1/me", None).await;
    assert_eq!(st_cookie, StatusCode::OK);
    assert_eq!(me_cookie["auth_mode"], "cookie");
    assert_ne!(me_cookie["csrf_token"], "");

    let (st_tok, me_tok) = e
        .call_bearer(&e.mgmt_host, &tok_read.token, "get", "/api/v1/me")
        .await;
    assert_eq!(st_tok, StatusCode::OK);
    assert_eq!(me_tok["auth_mode"], "operator_token");
    assert_eq!(me_tok["csrf_token"], "");
    assert_eq!(me_tok["token_prefix"], tok_read.token_prefix);
    assert_eq!(me_tok["scopes"], json!(["admin.read"]));
    assert!(me_tok["expires_at"].is_string());

    // Segment checks reject empty, '.', '..', and encoded traversal segments.
    for bad_path in [
        "/api/v1/admin/budgets/.",
        "/api/v1/admin/budgets/..",
        "/api/v1/admin/budgets/%2e%2e",
        "/api/v1/admin/apps//releases",
        "/api/v1/admin/apps/..%2fother/releases",
    ] {
        let (st, _) = e.call_bearer(&e.mgmt_host, &tok_all.token, "get", bad_path).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "bad path {bad_path}");
    }

    // Single-scope metrics.scrape token can call revoke-self, then is rejected.
    let (st, rev) = e
        .call_bearer(
            &e.mgmt_host,
            &tok_metrics.token,
            "post",
            "/api/v1/admin/operator-tokens/revoke-self",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{rev}");
    let (st, _) = e
        .call_bearer(&e.mgmt_host, &tok_metrics.token, "get", "/api/v1/admin/metrics")
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}
