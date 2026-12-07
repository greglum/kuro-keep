//! End-to-end integration tests for Wave 3 Group/Team RBAC grants:
//! group CRUD, membership management, group_app + group_resource + group corpus grants, immediate
//! revocation on member removal or group deletion, and OIDC-vs-manual membership preservation.

use axum::{
    http::{Method, StatusCode},
    middleware::from_fn_with_state,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;

use crate::gp_support::{self, json_of, setup};

#[path = "../../src/openapi.rs"]
mod openapi;

#[tokio::test]
async fn group_rbac_grants_authorize_and_revoke_immediately() {
    let h = setup().await;

    // Create a fresh user with ZERO direct user_app_access and ZERO direct user_resource_grants.
    let member_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO principals (id, issuer, subject, display_name, is_operator)
         VALUES ($1, 'http://localhost:9090', $2, 'Group Member', false)",
    )
    .bind(member_id)
    .bind(format!("sub-{member_id}"))
    .execute(&h.db)
    .await
    .expect("member principal");

    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({ "name": "member-key", "app_id": h.app_id, "principal_id": member_id }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED, "member key: {kv}");
    let auth = format!("Bearer {}", kv["token"].as_str().expect("token"));

    // 1. Before any group grant, /v1/models is empty and /v1/chat/completions is 403.
    let (ms, mb) = h
        .send(h.req(
            Method::GET,
            &h.app_host,
            "/v1/models",
            &[("authorization", &auth)],
            None,
        ))
        .await;
    assert_eq!(ms, StatusCode::OK);
    assert_eq!(json_of(&mb)["data"].as_array().expect("data").len(), 0);

    let chat_body = json!({
        "model": h.model_id,
        "messages": [{ "role": "user", "content": "hello group" }],
        "max_tokens": 16
    });
    let (cs, cb) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(chat_body.clone()),
        ))
        .await;
    assert_eq!(
        cs,
        StatusCode::FORBIDDEN,
        "no grant yet: {}",
        String::from_utf8_lossy(&cb)
    );

    // 2. Create group, reject duplicate ID with 409, rename with PATCH.
    let group_id = format!("team-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let (gs, gv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/groups",
            json!({ "id": group_id, "display_name": "Analytics" }),
        )
        .await;
    assert_eq!(gs, StatusCode::CREATED, "create group: {gv}");
    let (gs_dup, _) = h
        .admin(
            Method::POST,
            "/api/v1/admin/groups",
            json!({ "id": group_id, "display_name": "Dup" }),
        )
        .await;
    assert_eq!(gs_dup, StatusCode::CONFLICT);
    let (ps, pv) = h
        .admin(
            Method::PATCH,
            &format!("/api/v1/admin/groups/{group_id}"),
            json!({ "display_name": "Analytics Team" }),
        )
        .await;
    assert_eq!(ps, StatusCode::OK, "patch group: {pv}");
    assert_eq!(pv["display_name"], "Analytics Team");

    // 3. Add member + grant group_app and group_resource -> immediate access on /v1/models & chat!
    let (ams, amv) = h
        .admin(
            Method::POST,
            &format!("/api/v1/admin/groups/{group_id}/members"),
            json!({ "principal_id": member_id }),
        )
        .await;
    assert_eq!(ams, StatusCode::CREATED, "add member: {amv}");
    let (ga_s, ga_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/grants",
            json!({ "type": "group_app", "group_id": group_id, "app_id": h.app_id }),
        )
        .await;
    assert_eq!(ga_s, StatusCode::CREATED, "group_app: {ga_v}");
    let (gr_s, gr_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/grants",
            json!({
                "type": "group_resource",
                "group_id": group_id,
                "resource_id": h.model_id,
                "operation": "model.generate"
            }),
        )
        .await;
    assert_eq!(gr_s, StatusCode::CREATED, "group_resource: {gr_v}");

    // Verify GET /api/v1/admin/grants lists group_app and group_resource with group_id filter.
    let (lg_s, lg_v) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/grants?type=group_resource&group_id={group_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(lg_s, StatusCode::OK, "list group_resource: {lg_v}");
    assert_eq!(lg_v["items"].as_array().expect("items").len(), 1);

    let (ms2, mb2) = h
        .send(h.req(
            Method::GET,
            &h.app_host,
            "/v1/models",
            &[("authorization", &auth)],
            None,
        ))
        .await;
    assert_eq!(ms2, StatusCode::OK);
    let models = json_of(&mb2);
    assert!(
        models["data"]
            .as_array()
            .expect("models")
            .iter()
            .any(|m| m["id"] == h.model_id),
        "model missing from /v1/models: {models}"
    );

    let (cs2, cb2) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(chat_body.clone()),
        ))
        .await;
    assert_eq!(
        cs2,
        StatusCode::OK,
        "group-authorized chat: {}",
        String::from_utf8_lossy(&cb2)
    );

    // 4. Removing the member revokes access on the very next request (zero cache).
    let (rms, _) = h
        .admin(
            Method::DELETE,
            &format!("/api/v1/admin/groups/{group_id}/members/{member_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(rms, StatusCode::NO_CONTENT);
    let (cs3, _) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(chat_body.clone()),
        ))
        .await;
    assert_eq!(
        cs3,
        StatusCode::FORBIDDEN,
        "revoked member must be denied immediately"
    );

    // 5. Re-adding member restores access; deleting the group cascades and revokes immediately.
    let (ams2, _) = h
        .admin(
            Method::POST,
            &format!("/api/v1/admin/groups/{group_id}/members"),
            json!({ "principal_id": member_id }),
        )
        .await;
    assert_eq!(ams2, StatusCode::CREATED);
    let (cs4, _) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(chat_body.clone()),
        ))
        .await;
    assert_eq!(cs4, StatusCode::OK);

    // Group corpus grant create, list, and delete round-trip.
    let (cg_s, cg_v) = h
        .admin(
            Method::POST,
            "/api/v1/admin/corpus-grants",
            json!({ "type": "group", "resource": h.model_id, "corpus": "kb-docs", "group": group_id }),
        )
        .await;
    assert_eq!(cg_s, StatusCode::CREATED, "group corpus grant: {cg_v}");
    let (cgl_s, cgl_v) = h
        .admin(
            Method::GET,
            &format!("/api/v1/admin/corpus-grants?resource={}", h.model_id),
            Value::Null,
        )
        .await;
    assert_eq!(cgl_s, StatusCode::OK);
    assert!(
        cgl_v["items"]
            .as_array()
            .expect("corpus items")
            .iter()
            .any(|i| i["type"] == "group" && i["group"] == group_id && i["corpus"] == "kb-docs"),
        "group corpus grant missing: {cgl_v}"
    );

    let (del_s, _) = h
        .admin(
            Method::DELETE,
            &format!("/api/v1/admin/groups/{group_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(del_s, StatusCode::NO_CONTENT);
    let (cs5, _) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/v1/chat/completions",
            &[("authorization", &auth)],
            Some(chat_body),
        ))
        .await;
    assert_eq!(
        cs5,
        StatusCode::FORBIDDEN,
        "deleted group must revoke immediately"
    );

    // 6. Audit events recorded for group lifecycle.
    let (as_, av) = h
        .admin(Method::GET, "/api/v1/admin/audit?target_kind=group", Value::Null)
        .await;
    assert_eq!(as_, StatusCode::OK);
    let actions: Vec<&str> = av["items"]
        .as_array()
        .expect("audit")
        .iter()
        .filter_map(|i| i["action"].as_str())
        .collect();
    for expected in [
        "group.create",
        "group.update",
        "group_member.add",
        "group_member.remove",
        "group.delete",
    ] {
        assert!(actions.contains(&expected), "missing {expected} in {actions:?}");
    }
}

#[tokio::test]
async fn revoking_only_app_access_blocks_mcp_discovery_and_browser_prompts() {
    let mut h = setup().await;
    // The shared harness mounts crate routes. OpenAPI is mounted by the server binary.
    h.router = h.router.merge(
        openapi::router()
            .layer(from_fn_with_state(
                access::SessionState::new(h.kernel.clone()),
                access::session_layer,
            ))
            .layer(from_fn_with_state(
                h.kernel.clone(),
                kernel::context::resolve_origin,
            ))
            .with_state(h.kernel.clone()),
    );

    // Create a prompt scoped to this app so prompt list/render have real data to protect.
    let prompt_id = format!("grp-pr-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let (ps, pv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/prompts",
            json!({
                "id": prompt_id,
                "display_name": "Secret Prompt",
                "app_id": h.app_id,
                "system_template": "Internal prompt",
                "user_template": "Hello {{name}}"
            }),
        )
        .await;
    assert_eq!(ps, StatusCode::CREATED, "prompt: {pv}");

    // Fresh user with a browser app session, an API key, a direct resource grant, and ONLY
    // group-based app access.
    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'http://localhost:9090', $2, false)")
        .bind(user_id)
        .bind(format!("sub-{user_id}"))
        .execute(&h.db)
        .await
        .expect("principal");
    sqlx::query("INSERT INTO user_resource_grants (principal_id, resource_id, operation) VALUES ($1, $2, 'model.generate')")
        .bind(user_id)
        .bind(&h.model_id)
        .execute(&h.db)
        .await
        .expect("direct resource grant");
    let req_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO resource_requests (id, app_id, principal_id, resource_id, resource_revision, operation, outcome)
         VALUES ($1, $2, $3, $4, 1, 'model.generate', 'ok')",
    )
    .bind(req_id)
    .bind(&h.app_id)
    .bind(user_id)
    .bind(&h.model_id)
    .execute(&h.db)
    .await
    .expect("request row");
    let sess_tok = format!("sess-{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO sessions (id, token_hash, principal_id, kind, app_id, host, csrf_token, expires_at) VALUES ($1,$2,$3,'app',$4,$5,$6,now() + interval '1 hour')")
        .bind(Uuid::new_v4())
        .bind(kernel::sha256_hex(&sess_tok))
        .bind(user_id)
        .bind(&h.app_id)
        .bind(&h.app_host)
        .bind(gp_support::CSRF)
        .execute(&h.db)
        .await
        .expect("app session");
    let user_cookie = format!("mw_session={sess_tok}");
    let (ks, kv) = h
        .admin(
            Method::POST,
            "/api/v1/admin/api-keys",
            json!({ "name": "mcp-app-check", "app_id": h.app_id, "principal_id": user_id }),
        )
        .await;
    assert_eq!(ks, StatusCode::CREATED);
    let auth = format!("Bearer {}", kv["token"].as_str().expect("tok"));

    let group_id = format!("appgrp-{}", &Uuid::new_v4().simple().to_string()[..8]);
    assert_eq!(
        h.admin(
            Method::POST,
            "/api/v1/admin/groups",
            json!({ "id": group_id, "display_name": "App Group" }),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        h.admin(
            Method::POST,
            &format!("/api/v1/admin/groups/{group_id}/members"),
            json!({ "principal_id": user_id }),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        h.admin(
            Method::POST,
            "/api/v1/admin/grants",
            json!({ "type": "group_app", "group_id": group_id, "app_id": h.app_id }),
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // With group_app active: MCP tools/list, MCP prompts/list, and browser /_mw/api/v1/prompts work.
    let (s1, b1) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            "/mcp",
            &[("authorization", &auth)],
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} })),
        ))
        .await;
    assert_eq!(s1, StatusCode::OK);
    assert!(
        json_of(&b1)["result"]["tools"]
            .as_array()
            .is_some_and(|t| !t.is_empty())
    );

    let (s2, _) = h
        .send(h.req(
            Method::GET,
            &h.app_host,
            "/_mw/api/v1/prompts",
            &[("cookie", &user_cookie)],
            None,
        ))
        .await;
    assert_eq!(s2, StatusCode::OK);

    let request_path = format!("/_mw/api/v1/requests/{req_id}");
    let openapi_path = "/_mw/api/v1/openapi.json";
    let (request_status, request_body) = h
        .send(h.req(
            Method::GET,
            &h.app_host,
            &request_path,
            &[("cookie", &user_cookie)],
            None,
        ))
        .await;
    assert_eq!(request_status, StatusCode::OK);
    assert_eq!(json_of(&request_body)["id"], req_id.to_string());
    let (openapi_status, _) = h
        .send(h.req(
            Method::GET,
            &h.app_host,
            openapi_path,
            &[("cookie", &user_cookie)],
            None,
        ))
        .await;
    assert_eq!(openapi_status, StatusCode::OK);

    // Revoke ONLY group_app (retaining API key, browser session, and direct resource grant).
    assert_eq!(
        h.admin(
            Method::DELETE,
            "/api/v1/admin/grants",
            json!({ "type": "group_app", "group_id": group_id, "app_id": h.app_id }),
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    // MCP tools/list, prompts/list, and resources/list all return JSON-RPC forbidden error.
    for method in ["tools/list", "prompts/list", "resources/list"] {
        let (s, b) = h
            .send(h.req(
                Method::POST,
                &h.app_host,
                "/mcp",
                &[("authorization", &auth)],
                Some(json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": {} })),
            ))
            .await;
        assert_eq!(s, StatusCode::OK, "{method}");
        let v = json_of(&b);
        assert!(v["error"].is_object(), "{method} must fail closed: {v}");
    }

    for path in ["/_mw/api/v1/prompts", &request_path, openapi_path] {
        let (status, _) = h
            .send(h.req(Method::GET, &h.app_host, path, &[("cookie", &user_cookie)], None))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let origin = format!("http://{}", h.app_host);
    let (pr_after, _) = h
        .send(h.req(
            Method::POST,
            &h.app_host,
            &format!("/_mw/api/v1/prompts/{prompt_id}/render"),
            &[
                ("cookie", &user_cookie),
                ("x-csrf-token", gp_support::CSRF),
                ("origin", &origin),
            ],
            Some(json!({ "variables": { "name": "x" } })),
        ))
        .await;
    assert_eq!(pr_after, StatusCode::FORBIDDEN);
}
