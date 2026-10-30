//! Test-only database bootstrap shared by the crates' integration harnesses
//! (`features = ["test-support"]` in dev-dependencies).

use sqlx::{Connection, PgConnection};

/// Create the database named by `url` through the server's `postgres` database, dropping it
/// first when `recreate`. The name must be a plain identifier. Losing a parallel create race is
/// fine, so a failed `CREATE DATABASE` is ignored; connecting afterwards surfaces real failures.
pub async fn create_database(url: &str, recreate: bool) {
    let parsed = url::Url::parse(url).expect("test database URL");
    let name = parsed.path().trim_start_matches('/');
    assert!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "test database name must be a plain identifier: {name:?}"
    );
    let mut admin_url = parsed.clone();
    admin_url.set_path("/postgres");
    let mut admin = PgConnection::connect(admin_url.as_str())
        .await
        .expect("connect to the postgres database");
    if recreate {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
        )))
        .execute(&mut admin)
        .await
        .expect("drop the test database");
    }
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
        .execute(&mut admin)
        .await;
}
