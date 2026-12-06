use axum::http::StatusCode;

use super::{PREVIEW, env, site, unique};

#[tokio::test]
async fn cookieless_preview_requires_a_single_public_app_for_the_host_and_release() {
    let (a, b, release) = (unique("a"), unique("b"), unique("rel"));
    let e = env(&[(&a, "public"), (&b, "public")]).await;
    let path = format!("/_r/{release}/app.js");
    let label = "pv-0123456789abcdef0123456789abcdef";
    let host = format!("{label}.{PREVIEW}");
    for app in [&a, &b] {
        let staged = e.upload(app, site(app, &release)).await;
        assert_eq!(staged.status, StatusCode::CREATED);
        for _ in 0..2 {
            sqlx::query(
                "INSERT INTO preview_access (access_hash, principal_id, app_id, release_id, expires_at)
                 VALUES ($1, $2, $3, $4, now() + interval '1 minute')",
            )
            .bind(format!("{label}:{}", unique("access")))
            .bind(e.operator)
            .bind(app)
            .bind(&release)
            .execute(&e.kernel.db)
            .await
            .unwrap();
        }
        let status = if app == &a {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(e.get(&host, &path).await.status, status);
    }
}
