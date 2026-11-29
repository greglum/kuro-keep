#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! The operator corpus-grant list pages every grant once, in (resource, corpus, type, grantee,
//! document) order, with or without a resource filter, and refuses a cursor it did not issue.

mod common;

use axum::http::StatusCode;
use common::{Env, env, unique};
use serde_json::{Value, json};

/// Every page of the list for `query`, `limit` items at a time: (items, pages).
async fn walk(e: &Env, query: &[(&str, &str)], limit: &str) -> (Vec<Value>, usize) {
    let (mut items, mut pages, mut cursor) = (Vec::new(), 0, None::<String>);
    loop {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        q.extend_pairs(query).append_pair("limit", limit);
        if let Some(c) = &cursor {
            q.append_pair("cursor", c);
        }
        let path = format!("/api/v1/admin/corpus-grants?{}", q.finish());
        let (s, v) = e.call("GET", &path, &[], Value::Null).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        items.extend(v["items"].as_array().unwrap().iter().cloned());
        pages += 1;
        match v["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => return (items, pages),
        }
    }
}

/// The sort key the list orders by, from an item.
fn key(i: &Value) -> (String, String, String, String, String) {
    let s = |f: &str| i[f].as_str().unwrap_or("").to_owned();
    let who = if i["type"] == "app" {
        s("app")
    } else {
        s("principal")
    };
    (s("resource"), s("corpus"), s("type"), who, s("document"))
}

#[tokio::test]
async fn corpus_grants_page_in_order_once_each() {
    let e = env(|_| {}).await;
    let res = unique("cg-");
    e.create_resource(&res, "model", e.model_config(16)).await;
    let apps = [unique("cg-app-"), unique("cg-app-")];
    for app in &apps {
        sqlx::query("INSERT INTO apps (id, display_name) VALUES ($1, 'Grants')")
            .bind(app)
            .execute(e.db())
            .await
            .unwrap();
    }
    let people: Vec<uuid::Uuid> = (0..3).map(|_| uuid::Uuid::new_v4()).collect();
    for p in &people {
        sqlx::query("INSERT INTO principals (id, issuer, subject) VALUES ($1, 'test', $2)")
            .bind(p)
            .bind(p.to_string())
            .execute(e.db())
            .await
            .unwrap();
    }
    let grants = [
        json!({ "type": "app", "corpus": "c1", "app": apps[1] }),
        json!({ "type": "app", "corpus": "c1", "app": apps[0] }),
        json!({ "type": "app", "corpus": "c2", "app": e.app }),
        json!({ "type": "user", "corpus": "c1", "principal": people[2] }),
        json!({ "type": "user", "corpus": "c1", "principal": people[0] }),
        json!({ "type": "user", "corpus": "c2", "principal": people[1] }),
        json!({ "type": "document", "corpus": "c1", "principal": people[1], "document": "d2" }),
        json!({ "type": "document", "corpus": "c1", "principal": people[1], "document": "d1" }),
        json!({ "type": "document", "corpus": "c2", "principal": people[0], "document": "d1" }),
    ];
    for g in &grants {
        let mut body = g.clone();
        body["resource"] = json!(res);
        let (s, v) = e
            .call("POST", "/api/v1/admin/corpus-grants", &[], body.clone())
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        // Re-granting the same row is a 200 OK no-op.
        let (s2, v2) = e.call("POST", "/api/v1/admin/corpus-grants", &[], body).await;
        assert_eq!((s2, v2["changed"].as_u64()), (StatusCode::OK, Some(0)), "{v2}");
    }

    let (items, pages) = walk(&e, &[("resource", &res)], "2").await;
    let keys: Vec<_> = items.iter().map(key).collect();
    let mut expect = keys.clone();
    expect.sort();
    expect.dedup();
    assert_eq!(
        (keys.len(), pages),
        (grants.len(), 5),
        "each grant once: {keys:?}"
    );
    assert_eq!(keys, expect, "in order");

    // Without the filter, every grant appears once, and these in the same order. Other tests'
    // resource ids are compared with the database's collation, so only these are checked in order.
    let (all, _) = walk(&e, &[], "3").await;
    let all: Vec<_> = all.iter().map(key).collect();
    let mut once = all.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), all.len(), "every grant once");
    let mine: Vec<_> = all.into_iter().filter(|k| k.0 == res).collect();
    assert_eq!(mine, keys);

    let (s, v) = e
        .call("GET", "/api/v1/admin/corpus-grants?cursor=nope", &[], Value::Null)
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed")),
        "{v}"
    );

    // Deleting the resource, apps and people removes their grants (ON DELETE CASCADE).
    let db = e.db();
    sqlx::query("DELETE FROM resources WHERE id = $1")
        .bind(&res)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM apps WHERE id = ANY($1)")
        .bind(&apps[..])
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM principals WHERE id = ANY($1)")
        .bind(&people[..])
        .execute(db)
        .await
        .unwrap();
}
