#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Connection secret files: a FIFO or a symlinked last component inside the secrets directory is
//! refused, and the check never waits on a FIFO writer.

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
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["auth"]["secret"]["set"], true);
    for p in [&fifo, &link, &target] {
        let _ = std::fs::remove_file(p);
    }
}
