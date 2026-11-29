#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Connection secret files: a FIFO, a symlinked last component or a subdirectory replaced by a
//! symlink inside the secrets directory is refused, and the check never waits on a FIFO writer.
//! Device nodes are covered by the unit test in `connection/secrets.rs` (no root needed there).

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{env, unique};
use serde_json::json;

#[tokio::test]
async fn fifos_and_symlinked_files_inside_the_directory_are_refused() {
    let e = env(|_| {}).await;
    let fifo = e.dir.join(unique("fifo-"));
    let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success(), "mkfifo");
    let target = e.dir.join(unique("target-"));
    std::fs::write(&target, "sk-test-not-a-real-key").unwrap();
    let link = e.dir.join(unique("link-"));
    std::os::unix::fs::symlink(&target, &link).unwrap();

    for path in [&fifo, &link] {
        let secret = format!("file:{}", path.display());
        let body = json!({ "id": unique("sf-"), "display_name": "file", "protocol": "openai_compatible",
                           "base_url": "https://llm.example.com/v1", "auth": { "kind": "bearer", "secret": secret } });
        let (s, v) = tokio::time::timeout(Duration::from_secs(10), e.create_connection(body))
            .await
            .expect("the check must not block on the file");
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{secret}: {v}");
        assert!(v.to_string().contains("regular files"), "{v}");
    }

    // The target itself is a plain in-scope file and is accepted.
    let secret = format!("file:{}", target.display());
    let body = json!({ "id": unique("sf-"), "display_name": "file", "protocol": "openai_compatible",
                       "base_url": "https://llm.example.com/v1", "auth": { "kind": "bearer", "secret": secret } });
    let (s, v) = e.create_connection(body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["auth"]["secret"]["set"], true);
    for p in [&fifo, &link, &target] {
        let _ = std::fs::remove_file(p);
    }
}

fn file_conn(path: &std::path::Path) -> serde_json::Value {
    json!({ "id": unique("sf-"), "display_name": "file", "protocol": "openai_compatible",
            "base_url": "https://llm.example.com/v1",
            "auth": { "kind": "bearer", "secret": format!("file:{}", path.display()) } })
}

#[tokio::test]
async fn a_subdirectory_swapped_for_a_symlink_is_refused() {
    let e = env(|_| {}).await;
    let real = e.dir.join(unique("real-"));
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("key"), "sk-test-not-a-real-key").unwrap();

    // Nested files are fine when every component is a real directory.
    let (s, v) = e.create_connection(file_conn(&real.join("key"))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["auth"]["secret"]["set"], true);
    // A missing subdirectory is "not set yet", not an error.
    let (s, v) = e
        .create_connection(file_conn(&e.dir.join(unique("absent-")).join("key")))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["auth"]["secret"]["set"], false);

    // The same path after the directory is swapped for a symlink to an identical one.
    let swapped = e.dir.join(unique("swapped-"));
    std::os::unix::fs::symlink(&real, &swapped).unwrap();
    let (s, v) = e.create_connection(file_conn(&swapped.join("key"))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("no symlink"), "{v}");

    // A connection saved while the path was real reads `set: false` once it is swapped.
    let conn = file_conn(&swapped.join("key"));
    let id = conn["id"].as_str().unwrap().to_owned();
    std::fs::remove_file(&swapped).unwrap();
    std::fs::create_dir(&swapped).unwrap();
    std::fs::write(swapped.join("key"), "sk-test-not-a-real-key").unwrap();
    let (s, v) = e.create_connection(conn).await;
    assert_eq!(
        (s, v["auth"]["secret"]["set"].as_bool()),
        (StatusCode::CREATED, Some(true)),
        "{v}"
    );
    std::fs::remove_dir_all(&swapped).unwrap();
    std::os::unix::fs::symlink(&real, &swapped).unwrap();
    let path = format!("/api/v1/admin/connections/{id}");
    // A rename skips the settings checks (so a legacy row can be renamed or disabled); the
    // listing still shows the reference unusable, and reading it refuses the symlink at use.
    let (s, v) = e
        .call("PATCH", &path, &[], json!({ "display_name": "renamed" }))
        .await;
    assert_eq!(s, StatusCode::OK, "a rename does not re-check the reference: {v}");
    assert_eq!(v["auth"]["secret"]["set"], false, "{v}");
    let auth =
        json!({ "auth": { "kind": "bearer", "secret": format!("file:{}", swapped.join("key").display()) } });
    let (s, v) = e.call("PATCH", &path, &[], auth).await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an auth edit re-checks the reference: {v}"
    );
    let mut cursor = String::new();
    let row = loop {
        let page = format!("/api/v1/admin/connections?limit=100&cursor={cursor}");
        let (_, v) = e.call("GET", &page, &[], json!(null)).await;
        let items = v["items"].as_array().unwrap();
        if let Some(row) = items.iter().find(|c| c["id"] == id.as_str()) {
            break row.clone();
        }
        cursor = v["next_cursor"]
            .as_str()
            .expect("the connection is listed")
            .to_owned();
    };
    assert_eq!(row["auth"]["secret"]["set"], false, "{row}");
    let _ = std::fs::remove_file(&swapped);
    let _ = std::fs::remove_dir_all(&real);
}
